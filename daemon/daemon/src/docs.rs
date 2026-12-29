//! Project docs of the workspace crate, plus the watcher that needs a daemon.

pub use crate::docs_watch::reconcile;
// `index` is a function and a module, so it cannot be listed item by item.
pub use akort_daemon_supervisor::harness::doc_hints::DocHints;
pub use akort_daemon_workspace::docs::{
    REPO_BINDING_KIND, for_files, index, list_stale, mark_verified, read, rebuild_index, search,
    set_project_repo, upsert,
};

pub mod stale {
    pub use akort_daemon_workspace::docs::stale::on_head_advanced;
}
