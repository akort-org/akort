use crate::client::{
    Rpc, get_project_favicon_request, get_project_request, list_project_records_request,
};
use crate::command::Command;
use crate::store::bounded::{check_row, rid};
use crate::store::listing::list_all_pages;
use crate::store::publish::dispatch;
use crate::store::reduce::ProjectReadGuard;
use crate::store::validate::require_text;
use crate::store::{AkortStore, PagedList};
use crate::v1;

impl AkortStore {
    pub fn set_project_repo(&self, project_id: &str, repo_root: &str) -> Rpc<v1::Receipt> {
        let meta = self.meta(self.project_target(project_id), 0);
        self.submit_built(Command::set_project_repo(meta, project_id, repo_root))
    }

    /// Opens a folder of the host as a project; the receipt names the project it already was, if any.
    pub fn open_folder(&self, path: &str) -> Rpc<v1::Receipt> {
        self.submit_built(Command::open_folder(self.meta(self.target(), 0), path))
    }

    pub fn get_project(&self, project_id: &str) -> Rpc<v1::GetProjectResponse> {
        let inner = self.inner.clone();
        let request = get_project_request(self.project_target(project_id));
        let key = format!("project:{project_id}");
        Box::pin(async move {
            let request = request?;
            let mut read_guard = ProjectReadGuard::new(inner.clone());
            let generation = inner.state.lock().begin_refresh();
            let response = inner.client.get_project(request).await?;
            if let Some(project) = response.project.clone() {
                let read_cut = response.at.as_ref().map_or(0, |c| c.cursor);
                let checked = check_row(&project);
                let mut state = inner.state.lock();
                if let Some(epoch) = response.at.as_ref().map(|c| c.stream_epoch.as_str()) {
                    state.table.observe_epoch(epoch);
                    state.project_sync.observe_epoch(epoch);
                }
                if state.accept_generation(&key, generation) {
                    if checked.is_err() {
                        state.view.rejected_malformed_events =
                            state.view.rejected_malformed_events.saturating_add(1);
                    }
                    if let Err(err) = checked {
                        read_guard.finish(&mut state);
                        return Err(err);
                    }
                    let id = rid(&project.r#ref);
                    if state.project_sync.allows_point_read(id, read_cut) {
                        if let Err(err) = state.view.apply_project(project) {
                            read_guard.finish(&mut state);
                            return Err(err);
                        }
                        inner.publish(&mut state);
                    }
                    read_guard.finish(&mut state);
                } else {
                    read_guard.finish(&mut state);
                    checked?;
                }
            }
            Ok(response)
        })
    }

    pub fn list_project_records(
        &self,
        filter: Option<v1::ProjectArchiveFilter>,
        window: v1::Window,
    ) -> Rpc<v1::ListProjectRecordsResponse> {
        let mut window = window;
        let target = window.target.get_or_insert_with(|| self.target());
        if target.environment_id.is_empty() {
            target.environment_id = self.inner.scope.environment_id.clone();
        }
        self.inner
            .client
            .list_project_records(list_project_records_request(window, filter))
    }

    pub fn refresh_projects(&self) -> Rpc<PagedList<v1::Project>> {
        let inner = self.inner.clone();
        let window = self.list_window();
        Box::pin(async move {
            let read_guard = ProjectReadGuard::new(inner.clone());
            let generation = inner.state.lock().begin_refresh();
            let client = inner.client.clone();
            let (listed, at) = list_all_pages(
                None,
                |token, size| {
                    client.list_project_records(list_project_records_request(
                        window(token, size),
                        Some(v1::ProjectArchiveFilter::All),
                    ))
                },
                |r| (r.rows, r.page, r.at),
            )
            .await?;
            Ok(inner.install_listed_projects(generation, listed, at, read_guard))
        })
    }

    pub fn upsert_project(
        &self,
        project_id: Option<&str>,
        name: impl Into<String>,
        workspace_ref: Option<v1::Ref>,
        settings: v1::ProjectSettings,
        expected_revision: Option<u64>,
    ) -> Rpc<v1::Receipt> {
        let target = match project_id {
            Some(id) => self.project_target(id),
            None => self.target(),
        };
        let meta = self.meta(target, expected_revision.unwrap_or(0));
        self.submit_built(Command::upsert_project(meta, name, workspace_ref, settings))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_project(
        &self,
        project_id: &str,
        name: Option<String>,
        archived: Option<bool>,
        set_icon: bool,
        icon: Option<v1::ProjectIcon>,
        favicon_path: Option<String>,
        set_tracked_folders: bool,
        tracked_folders: Vec<v1::TrackedFolder>,
        expected_revision: Option<u64>,
    ) -> Rpc<v1::Receipt> {
        self.update_project_with_memory_limits(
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
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_project_with_memory_limits(
        &self,
        project_id: &str,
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
    ) -> Rpc<v1::Receipt> {
        let built = require_text("project_id", project_id).and_then(|()| {
            let meta = self.meta(
                self.project_target(project_id),
                expected_revision.unwrap_or(0),
            );
            let cmd = Command::update_project(
                meta,
                name,
                archived,
                set_icon,
                icon,
                favicon_path,
                set_tracked_folders,
                tracked_folders,
            )?;
            if memory_max_mib.is_some() || memory_high_mib.is_some() {
                cmd.with_memory_limits(memory_max_mib, memory_high_mib)
            } else {
                Ok(cmd)
            }
        });
        self.submit_built(built)
    }

    pub fn get_project_favicon(&self, project_id: &str) -> Rpc<v1::GetProjectFaviconResponse> {
        let request = get_project_favicon_request(self.project_target(project_id));
        dispatch(request, |request| {
            self.inner.client.get_project_favicon(request)
        })
    }
}
