//! Project management session actions: project settings modal, archiving, and folder-scoped threads.

use gpui::Context;

use crate::favicon_cache::FaviconCache;
use crate::session::DesktopSession;
use crate::v1;

impl DesktopSession {
    pub fn project_by_id(&self, project_id: &str) -> Option<v1::Project> {
        if self.projects_hydrated {
            return self.snapshot.projects.get(project_id).cloned();
        }
        if let Some(project) = self.snapshot.projects.get(project_id) {
            return Some(project.clone());
        }
        self.all_projects()
            .into_iter()
            .find(|project| project.r#ref.as_ref().is_some_and(|r| r.id == project_id))
    }

    /// The project's stored name, or the readable form of its id while no name is known.
    pub(crate) fn project_name(&self, project_id: &str) -> String {
        self.project_by_id(project_id)
            .map(|project| project.name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| crate::views::overlays::project_display_name(project_id))
    }

    pub(crate) fn clear_project_settings_state(&mut self, cx: &mut Context<Self>) -> bool {
        if self.project_settings_project_id.take().is_some() {
            self.project_settings_session_seq =
                self.project_settings_session_seq.wrapping_add(1).max(1);
            crate::views::project_settings::reset_closed_modal_state(cx.entity_id(), cx);
            true
        } else {
            false
        }
    }

    pub fn open_project_settings(&mut self, project_id: String, cx: &mut Context<Self>) {
        if project_id.trim().is_empty() {
            return;
        }
        self.clear_main_window_context_menu();
        self.account_popover_open = false;
        self.set_new_thread_popover_open(false);
        self.new_thread_initial_project_id = None;
        self.route_picker_open = false;
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.reset_palette_search_state();
        self.import_modal_open = false;
        self.project_settings_session_seq =
            self.project_settings_session_seq.wrapping_add(1).max(1);
        crate::views::project_settings::reset_closed_modal_state(cx.entity_id(), cx);
        self.project_settings_project_id = Some(project_id);
        cx.notify();
    }

    pub fn close_project_settings(&mut self, cx: &mut Context<Self>) {
        if self.clear_project_settings_state(cx) {
            cx.notify();
        }
    }

    pub fn open_new_thread_popover_for(
        &mut self,
        project_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.clear_main_window_context_menu();
        self.account_popover_open = false;
        self.route_picker_open = false;
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.clear_project_settings_state(cx);
        self.new_thread_initial_project_id = project_id.filter(|id| !id.trim().is_empty());
        self.set_new_thread_popover_open(true);
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_project_settings(
        &mut self,
        project_id: String,
        name: Option<String>,
        archived: Option<bool>,
        set_icon: bool,
        icon: Option<v1::ProjectIcon>,
        favicon_path: Option<String>,
        set_tracked_folders: bool,
        tracked_folders: Vec<v1::TrackedFolder>,
        expected_revision: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        self.update_project_settings_with_callback(
            project_id,
            name,
            archived,
            set_icon,
            icon,
            favicon_path,
            set_tracked_folders,
            tracked_folders,
            expected_revision,
            cx,
            |_, _, _| {},
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_project_settings_with_callback(
        &mut self,
        project_id: String,
        name: Option<String>,
        archived: Option<bool>,
        set_icon: bool,
        icon: Option<v1::ProjectIcon>,
        favicon_path: Option<String>,
        set_tracked_folders: bool,
        tracked_folders: Vec<v1::TrackedFolder>,
        expected_revision: Option<u64>,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<(), String>, &mut Context<Self>) + 'static,
    ) {
        let rpc = self.store.update_project(
            &project_id,
            name,
            archived,
            set_icon,
            icon,
            favicon_path,
            set_tracked_folders,
            tracked_folders,
            expected_revision.filter(|&rev| rev > 0),
        );
        self.run_receipt_with_result("update project", rpc, cx, move |session, result, cx| {
            let outcome = match result {
                Ok(_) => {
                    cx.default_global::<FaviconCache>().invalidate(&project_id);
                    session.apply_store_snapshot(session.store.snapshot(), cx);
                    session.refresh_projects(cx);
                    Ok(())
                }
                Err(err) => Err(err),
            };
            on_done(session, outcome, cx);
        });
    }

    pub fn toggle_project_archived(
        &mut self,
        project_id: String,
        archived: bool,
        cx: &mut Context<Self>,
    ) {
        let expected_revision = self
            .project_by_id(&project_id)
            .and_then(|p| p.r#ref.map(|r| r.revision))
            .filter(|&rev| rev > 0);
        self.update_project_settings(
            project_id,
            None,
            Some(archived),
            false,
            None,
            None,
            false,
            Vec::new(),
            expected_revision,
            cx,
        );
    }
}
