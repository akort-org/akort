//! Projects of the workspace crate, plus the admissions that need a daemon.

pub use crate::bound::projects::{admit_update_project, admit_upsert_project};
pub use akort_daemon_workspace::projects::{
    AdmittedProjectFolders, MAX_PROJECT_ID_BYTES, MAX_PROJECT_NAME_BYTES, WORKSPACE_REF_KIND,
    admit_tracked_folders, delete_project_settings, eligible_project_folders,
    filter_projects_by_archive, next_project_id, project_tracked_folder_paths,
    read_project_settings, resolve_project_root, resolve_project_root_with_workspaces,
    update_project, update_project_admitted, upsert_project, upsert_project_admitted,
    write_project_settings,
};

pub mod favicon {
    pub use akort_daemon_workspace::projects::favicon::{
        AUTO_FAVICON_CANDIDATES, resolve_project_favicon,
    };
}
