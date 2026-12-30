//! The project list, and creating or configuring projects.

use gpui::Context;

use super::DesktopSession;
use crate::v1;

impl DesktopSession {
    pub fn all_projects(&self) -> Vec<v1::Project> {
        self.snapshot.projects.values().cloned().collect()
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
        let handle = self.rt.spawn(self.store.refresh_projects());
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                session.projects_fetch_in_flight = false;
                let snapshot_changed = session.apply_store_snapshot(session.store.snapshot(), cx);
                let error = match outcome {
                    Ok(Ok(_)) => None,
                    Ok(Err(error)) => Some(error.to_string()),
                    Err(join) => Some(join.to_string()),
                };
                if let Some(message) = error {
                    tracing::warn!(reason = %message, "project list unavailable");
                    session.projects_error = Some(message);
                    cx.notify();
                    return;
                }
                let first_load = !std::mem::replace(&mut session.projects_loaded, true);
                if first_load || snapshot_changed {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Creates a project over `workspace_ref`, named after its folder.
    pub fn create_project(&mut self, workspace_ref: v1::Ref, cx: &mut Context<Self>) {
        let name = akort_proto::normalize_tracked_folder_name(&workspace_ref.id, "");
        let rpc = self.store.upsert_project(
            None,
            name,
            Some(workspace_ref),
            v1::ProjectSettings::default(),
            Some(0),
        );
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
