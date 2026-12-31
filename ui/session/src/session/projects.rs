//! Project management session actions: project settings, archiving, and folder-scoped threads.

use gpui::Context;

use crate::favicon_cache::FaviconCache;
use crate::session::{DesktopSession, SettingsPage, failures::Failure};
use crate::v1;

/// The project's own revision after the command, read from the entity the receipt names.
fn committed_revision(receipt: &v1::Receipt, project_id: &str) -> Option<u64> {
    let revision = receipt
        .result
        .as_ref()
        .filter(|result| result.kind == "projects" && result.id == project_id)
        .map(|result| result.revision)
        .filter(|&revision| revision > 0);
    if revision.is_none() {
        tracing::warn!(
            project_id,
            "project saved, but the receipt does not name its new revision"
        );
    }
    revision
}

impl DesktopSession {
    pub fn project_by_id(&self, project_id: &str) -> Option<v1::Project> {
        self.snapshot.projects.get(project_id).cloned()
    }

    /// The project's stored name, or the readable form of its id while no name is known.
    #[doc(hidden)]
    pub fn project_name(&self, project_id: &str) -> String {
        self.project_by_id(project_id)
            .map(|project| project.name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| crate::project_index::project_display_name(project_id))
    }

    pub fn open_project_settings(&mut self, project_id: String, cx: &mut Context<Self>) {
        if !project_id.trim().is_empty() {
            self.open_settings(SettingsPage::Project(project_id), cx);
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
        self.submit_project_settings(
            project_id,
            name,
            archived,
            set_icon,
            icon,
            favicon_path,
            set_tracked_folders,
            tracked_folders,
            None,
            None,
            expected_revision,
            |message| Failure::action(message, None),
            cx,
            |_, _, _| {},
        );
    }

    /// Hands `on_done` the revision the save gave the project, `None` when the host did not name it.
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
        on_done: impl FnOnce(&mut Self, Result<Option<u64>, String>, &mut Context<Self>) + 'static,
    ) {
        self.update_project_settings_with_memory_callback(
            project_id,
            name,
            archived,
            set_icon,
            icon,
            favicon_path,
            set_tracked_folders,
            tracked_folders,
            None,
            None,
            expected_revision,
            cx,
            on_done,
        );
    }

    /// Same as `update_project_settings_with_callback`, carrying optional memory-limit updates in one save.
    #[allow(clippy::too_many_arguments)]
    pub fn update_project_settings_with_memory_callback(
        &mut self,
        project_id: String,
        name: Option<String>,
        archived: Option<bool>,
        set_icon: bool,
        icon: Option<v1::ProjectIcon>,
        favicon_path: Option<String>,
        set_tracked_folders: bool,
        tracked_folders: Vec<v1::TrackedFolder>,
        memory_max_mib: Option<u32>,
        memory_high_mib: Option<u32>,
        expected_revision: Option<u64>,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<Option<u64>, String>, &mut Context<Self>) + 'static,
    ) {
        self.submit_project_settings(
            project_id,
            name,
            archived,
            set_icon,
            icon,
            favicon_path,
            set_tracked_folders,
            tracked_folders,
            memory_max_mib,
            memory_high_mib,
            expected_revision,
            Failure::shown,
            cx,
            on_done,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_project_settings(
        &mut self,
        project_id: String,
        name: Option<String>,
        archived: Option<bool>,
        set_icon: bool,
        icon: Option<v1::ProjectIcon>,
        favicon_path: Option<String>,
        set_tracked_folders: bool,
        tracked_folders: Vec<v1::TrackedFolder>,
        memory_max_mib: Option<u32>,
        memory_high_mib: Option<u32>,
        expected_revision: Option<u64>,
        make_failure: impl FnOnce(String) -> Failure + 'static,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<Option<u64>, String>, &mut Context<Self>) + 'static,
    ) {
        let rpc = self.store.update_project_with_memory_limits(
            &project_id,
            name,
            archived,
            set_icon,
            icon,
            favicon_path,
            set_tracked_folders,
            tracked_folders,
            memory_max_mib,
            memory_high_mib,
            expected_revision.filter(|&rev| rev > 0),
        );
        self.run_receipt_with_result(
            "update project",
            rpc,
            make_failure,
            cx,
            move |session, result, cx| {
                let outcome = match result {
                    Ok(receipt) => {
                        let committed = committed_revision(&receipt, &project_id);
                        cx.default_global::<FaviconCache>().invalidate(&project_id);
                        session.apply_store_snapshot(session.store.snapshot(), cx);
                        session.refresh_projects(cx);
                        session.refresh_resource_usage_now(cx);
                        Ok(committed)
                    }
                    Err(err) => Err(err),
                };
                on_done(session, outcome, cx);
            },
        );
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
