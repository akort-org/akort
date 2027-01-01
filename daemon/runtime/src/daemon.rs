use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize};

use tokio::sync::Notify;
use zeroize::Zeroizing;

use akort_daemon_containment::daemon::instance;
use akort_daemon_containment::resources::Resources;
pub use akort_daemon_kernel::ipc::{LOCK_FILE, SESSION_TOKEN_FILE, UNIX_SOCKET_FILE};
use akort_daemon_mission::mission;
use akort_daemon_routing::routing::provider_port::AccountProviders;

use crate::clock::Clock;
use crate::mesh::DaemonCore;
use crate::plan_engine;
use crate::storage::Store;

mod accessors;
mod account_login;
mod activation;
/// Wire validators run in `Command::validate`, which refuses before any receipt row is written.
mod admit;
mod auth;
mod bridge;
mod command;
mod commands;
mod commit_dag;
#[doc(hidden)]
pub mod config;
mod draining;
mod ledger;
mod open;
mod pinned;
mod pr_reads;
mod reads;
mod receipts;
/// Remediation v1 commands: push token registry and local account login launch.
mod remediation;
mod request_turns;
mod state_lock;
mod submit;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
mod tests;
mod update_resume;
mod uploads;

pub use crate::identity::Actor;
pub use auth::{credential_digest, validate_plaintext_listener};
use bridge::reconcile_bridge_files_at;
#[doc(hidden)]
pub use command::AGENT_NOT_ADMITTING;
pub use command::{Admission, AdmitFuture, Command, CommandIdentity, SettledHook};
pub(crate) use command::{AuthorizeCheck, meta_identity};
use command::{apply_update_settled, schedule_command_settled, send_auto_title_hook};
pub use config::{DaemonConfig, PeerTransport};
pub(crate) use draining::{DRAINING_FOR_UPDATE, admitted_while_draining};
pub use instance::{DaemonInstance, instance_gone};
use ledger::LedgerRedact;
pub(crate) use request_turns::{RequestKey, RequestTurn, RequestTurns};
pub use state_lock::acquire_preflight_state_lock;
use state_lock::{acquire_state_lock, lock_state_dir_for_open, record_store_owner};
pub use update_resume::UpdateResumeCandidates;

const STATE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
pub const DEFAULT_RAM_HIGH_WATERMARK_PCT: u32 = 75;
pub const DEFAULT_RAM_LOW_WATERMARK_PCT: u32 = 65;
pub const DEFAULT_IDLE_HIBERNATE_SECS: u64 = 600;

pub struct AkortDaemon {
    pub(crate) store: Arc<Store>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) outbox_notify: Arc<Notify>,
    /// Signalled each time the outbox worker blocks (parked or in backoff) with no `outbox_notify` wake pending.
    pub(crate) outbox_parked: Arc<Notify>,
    pub(crate) active_outbox_workers: Arc<AtomicUsize>,
    pub(crate) agent_runner: Option<Arc<dyn mission::AgentRunner>>,
    title_generator: Arc<dyn mission::title::TitleGenerator>,
    account_providers: Arc<dyn AccountProviders>,
    user_home: Option<PathBuf>,
    active_title_jobs: Arc<parking_lot::Mutex<std::collections::HashSet<String>>>,
    self_weak: std::sync::OnceLock<std::sync::Weak<AkortDaemon>>,
    /// This daemon's process, stamped on every attempt it reserves.
    instance: String,
    /// Earlier daemon processes of this store not yet proven gone when this one took the lock.
    predecessors: Vec<DaemonInstance>,
    trusted_local_device: Option<String>,
    owner_session_token: Zeroizing<String>,
    allow_uncontained_local_workers: bool,
    ram_high_watermark_pct: u32,
    ram_low_watermark_pct: u32,
    idle_hibernate_secs: u64,
    #[cfg(any(test, feature = "dev-insecure-plaintext"))]
    allow_insecure_plaintext_remote: bool,
    workspaces: Option<Arc<akort_daemon_mission::harness::workspace::WorkspaceResolver>>,
    verify: plan_engine::verify::VerifyConfig,
    design_previewer: crate::design::preview::DesignPreviewer,
    design_jobs: akort_design_host::DesignJobs,
    resources: Option<Arc<Resources>>,
    /// Serializes bridge mints so `reconcile_bridge_token_files` never sweeps a concurrent mint's pending secret.
    bridge_mint: Arc<tokio::sync::Mutex<()>>,
    /// Signalled after an `ApplyUpdate(Daemon)` intent commits; the activation dispatcher waits on it.
    activation_notify: Arc<Notify>,
    /// Signalled after a schedule mutation commits or on shutdown; the scheduled tasks loop waits on it.
    schedule_notify: Arc<Notify>,
    /// The desktop windows attached over local IPC.
    desktop: Arc<crate::desktop::DesktopHub>,
    /// Set once an activation closes admission; external work is refused until the process restarts or rolls back.
    draining_for_update: Arc<AtomicBool>,
    /// The last T3 Code scans, for the stage and commit that follow a preview.
    pub(crate) import_scans: Arc<akort_daemon_import::import::KeptScans>,
    /// A commit of an import writes before its receipt, so equal request ids must not overlap.
    pub(crate) import_turns: RequestTurns,
    #[cfg(test)]
    enqueue_probe: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// Last on purpose: it owns the state lock, which must outlive this struct's own handle on `store`.
    core: Arc<DaemonCore>,
}

impl AkortDaemon {
    /// The slots shared by every design preview and attach of this daemon.
    pub fn design_jobs(&self) -> &akort_design_host::DesignJobs {
        &self.design_jobs
    }

    pub fn resources(&self) -> Option<&Arc<Resources>> {
        self.resources.as_ref()
    }
}

/// `Arc<DaemonCore>` rather than `DaemonCore`, so `&Arc<AkortDaemon>` coerces to `&Arc<DaemonCore>`.
impl std::ops::Deref for AkortDaemon {
    type Target = Arc<DaemonCore>;

    fn deref(&self) -> &Arc<DaemonCore> {
        &self.core
    }
}
