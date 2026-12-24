//! Project docs of the workspace crate, plus the watcher that needs a daemon.

pub use crate::docs_watch::{DocHints, reconcile};
pub(crate) use akort_daemon_workspace::docs::*;
pub use akort_daemon_workspace::docs::{
    REPO_BINDING_KIND, for_files, index, list_stale, mark_verified, read, rebuild_index, search,
    set_project_repo, stale, upsert,
};
