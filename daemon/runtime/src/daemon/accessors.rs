use std::path::Path;
use std::sync::Arc;

use akort_daemon_mission::mission;
use akort_daemon_routing::routing::provider_port::AccountProviders;
use tokio::sync::{Notify, watch};

use super::{AkortDaemon, DaemonInstance};
use crate::mesh::DaemonCore;
use crate::paging::ReadCut;
use crate::plan_engine;
use crate::storage::WriterFailure;

impl AkortDaemon {
    /// The host state this daemon shares with the mesh.
    pub fn core(&self) -> &Arc<DaemonCore> {
        &self.core
    }

    pub fn title_generator(&self) -> Arc<dyn mission::title::TitleGenerator> {
        Arc::clone(&self.title_generator)
    }

    pub fn account_providers(&self) -> &Arc<dyn AccountProviders> {
        &self.account_providers
    }

    pub fn user_home(&self) -> Option<&Path> {
        self.user_home.as_deref()
    }

    pub(crate) fn active_title_jobs(
        &self,
    ) -> Arc<parking_lot::Mutex<std::collections::HashSet<String>>> {
        Arc::clone(&self.active_title_jobs)
    }

    pub(crate) fn self_weak(&self) -> Option<std::sync::Weak<AkortDaemon>> {
        self.self_weak.get().cloned()
    }

    /// This daemon's OS process (`pid@start identity`): an in-process runtime outlives a store reopen, never the process.
    #[doc(hidden)]
    pub fn instance_id(&self) -> &str {
        &self.instance
    }

    /// Earlier daemon processes of this store, the current one included on a same-process reopen, not proven gone at open.
    #[doc(hidden)]
    pub fn predecessors(&self) -> &[DaemonInstance] {
        &self.predecessors
    }

    pub fn desktop(&self) -> &Arc<crate::desktop::DesktopHub> {
        &self.desktop
    }

    pub fn workspaces(
        &self,
    ) -> Option<&Arc<akort_daemon_mission::harness::workspace::WorkspaceResolver>> {
        self.workspaces.as_ref()
    }

    pub fn owner_session_token(&self) -> &str {
        self.owner_session_token.as_str()
    }

    pub fn trusted_local_device(&self) -> Option<&str> {
        self.trusted_local_device.as_deref()
    }

    pub fn allow_uncontained_local_workers(&self) -> bool {
        self.allow_uncontained_local_workers
    }

    pub fn ram_high_watermark_pct(&self) -> u32 {
        self.ram_high_watermark_pct
    }

    pub fn ram_low_watermark_pct(&self) -> u32 {
        self.ram_low_watermark_pct
    }

    pub fn idle_hibernate_secs(&self) -> u64 {
        self.idle_hibernate_secs
    }

    /// Fired after a commit that enqueues a `lease_revocation` or `kill_process` intent.
    #[doc(hidden)]
    pub fn process_effects_notify(&self) -> &Arc<Notify> {
        &self.store.process_effects_notify
    }

    /// `None` until the store's writer fails, then why.
    pub fn writer_failure(&self) -> watch::Receiver<Option<Arc<WriterFailure>>> {
        self.store.writer_failure()
    }

    pub fn verify_config(&self) -> &plan_engine::verify::VerifyConfig {
        &self.verify
    }

    pub(crate) fn cut(&self) -> ReadCut {
        ReadCut {
            env: self.store.env.clone(),
            epoch: self.store.epoch.clone(),
            head: self.store.head(),
        }
    }
}
