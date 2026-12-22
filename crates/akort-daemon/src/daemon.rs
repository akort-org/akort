use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize};

use tokio::sync::{Notify, watch};
use zeroize::Zeroizing;

use crate::authz::{self, ActorKind};
use crate::clock::Clock;
use crate::file_lock::HeldFileLock;
use crate::storage::Store;
use crate::{mesh, mission, plan_engine};

mod accessors;
mod activation;
/// Wire validators run in `Command::validate`, which refuses before any receipt row is written.
mod admit;
mod auth;
mod bridge;
mod command;
mod commands;
mod commit_dag;
mod config;
mod draining;
mod instance;
mod ledger;
mod open;
mod pr_reads;
mod reads;
mod receipts;
/// Remediation v1 commands: attachment sends, push token registry and local account login launch.
mod remediation;
mod state_lock;
mod submit;
#[cfg(test)]
mod tests;
mod update_resume;
mod uploads;

pub use auth::{credential_digest, validate_plaintext_listener};
use bridge::reconcile_bridge_files_at;
pub(crate) use command::{AGENT_NOT_ADMITTING, AuthorizeCheck, meta_identity};
pub use command::{Admission, AdmitFuture, Command, CommandIdentity, SettledHook};
use command::{
    apply_update_settled, schedule_command_settled, send_auto_title_hook,
    send_with_attachments_auto_title_hook,
};
pub use config::{DaemonConfig, PeerTransport};
pub(crate) use draining::{DRAINING_FOR_UPDATE, admitted_while_draining};
pub use instance::{DaemonInstance, instance_gone};
use ledger::{LedgerRedact, canonicalize_identity};
use reads::read_viewer;
pub use state_lock::acquire_preflight_state_lock;
use state_lock::{acquire_state_lock, lock_state_dir_for_open, record_store_owner};
pub use update_resume::UpdateResumeCandidates;
use uploads::MAX_UPLOAD_FILENAME_BYTES;

pub const SESSION_TOKEN_FILE: &str = "session.token";
pub const LOCK_FILE: &str = "akortd.lock";
const STATE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
pub const UNIX_SOCKET_FILE: &str = "akortd.sock";
pub const DEFAULT_RAM_HIGH_WATERMARK_PCT: u32 = 75;
pub const DEFAULT_RAM_LOW_WATERMARK_PCT: u32 = 65;
pub const DEFAULT_IDLE_HIBERNATE_SECS: u64 = 600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    pub principal: String,
    pub device: String,
    pub kind: ActorKind,
}

impl Default for Actor {
    fn default() -> Self {
        Self::owner()
    }
}

impl Actor {
    pub fn new(principal: impl Into<String>, device: impl Into<String>) -> Self {
        Self::owner_with(principal, device)
    }

    pub fn owner() -> Self {
        Self::owner_with("owner", "desktop-local")
    }

    pub fn owner_with(principal: impl Into<String>, device: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            device: device.into(),
            kind: ActorKind::Owner,
        }
    }

    pub fn device(principal: impl Into<String>, device: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            device: device.into(),
            kind: ActorKind::Device,
        }
    }

    pub fn agent(
        token_id: impl Into<String>,
        agent_id: impl Into<String>,
        role_key: impl Into<String>,
        mission_id: impl Into<String>,
        owner_epoch: u64,
        pin_generation: u64,
    ) -> Self {
        let agent_id = agent_id.into();
        let device = authz::agent_device_id(&agent_id);
        Self {
            principal: agent_id.clone(),
            device,
            kind: ActorKind::Agent {
                token_id: token_id.into(),
                agent_id,
                role_key: role_key.into(),
                mission_id: mission_id.into(),
                owner_epoch,
                pin_generation,
            },
        }
    }

    pub fn bridge(token_id: impl Into<String>, profile_id: impl Into<String>) -> Self {
        let token_id = token_id.into();
        let id = authz::bridge_device_id(&token_id);
        Self {
            principal: id.clone(),
            device: id,
            kind: ActorKind::Bridge {
                token_id,
                profile_id: profile_id.into(),
            },
        }
    }
}

pub struct AkortDaemon {
    pub(crate) store: Store,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) outbox_notify: Arc<Notify>,
    /// Signalled each time the outbox worker blocks (parked or in backoff) with no `outbox_notify` wake pending.
    pub(crate) outbox_parked: Arc<Notify>,
    pub(crate) shutdown_tx: watch::Sender<bool>,
    pub(crate) active_outbox_workers: Arc<AtomicUsize>,
    pub(crate) agent_runner: Option<Arc<dyn mission::AgentRunner>>,
    title_generator: Arc<dyn mission::title::TitleGenerator>,
    active_title_jobs: Arc<parking_lot::Mutex<std::collections::HashSet<String>>>,
    self_weak: std::sync::OnceLock<std::sync::Weak<AkortDaemon>>,
    state_dir: PathBuf,
    state_lock: parking_lot::Mutex<Option<HeldFileLock>>,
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
    mesh: mesh::MeshRuntime,
    mesh_work_root: Option<PathBuf>,
    workspaces: Option<Arc<crate::harness::workspace::WorkspaceResolver>>,
    verify: plan_engine::verify::VerifyConfig,
    akd_bridge: crate::design::akd_bridge::AkortDesignBridge,
    /// Serializes bridge mints so `reconcile_bridge_token_files` never sweeps a concurrent mint's pending secret.
    bridge_mint: Arc<tokio::sync::Mutex<()>>,
    /// Signalled after an `ApplyUpdate(Daemon)` intent commits; the activation dispatcher waits on it.
    activation_notify: Arc<Notify>,
    /// Signalled after a schedule mutation commits or on shutdown; the scheduled tasks loop waits on it.
    schedule_notify: Arc<Notify>,
    /// Set once an activation closes admission; external work is refused until the process restarts or rolls back.
    draining_for_update: Arc<AtomicBool>,
    /// Keeps the verified state directory pinned for the daemon's lifetime.
    _state_dir_pin: Option<crate::ipc::VerifiedDir>,
    #[cfg(test)]
    enqueue_probe: parking_lot::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}
