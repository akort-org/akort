//! Project memory limits: where an agent's processes start, and the systemd slices that hold them.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

pub mod keeper;
pub mod launch;
pub mod limits;
pub mod probe;
pub mod scopes;
pub mod slices;
pub mod usage;

pub use keeper::{LimitState, Permit, ProjectState};
pub use launch::{LaunchPrefix, Placement, Placements};

use crate::process::session_proof::SessionScopes;

pub const MIN_LIMIT_MIB: u32 = 1024;
pub const MIN_SHARED_BYTES: u64 = 4 << 30;

/// Why limits cannot work here. `step` is the probe step's stable name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable {
    pub step: &'static str,
    pub detail: String,
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "memory limits do not work on this computer ({}: {})",
            self.step, self.detail
        )
    }
}

/// The wish for one project; 0 in storage and proto means "not set" and becomes None here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProjectLimit {
    pub max_bytes: Option<u64>,
    pub high_bytes: Option<u64>,
}

pub type HostFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;
pub type HostWrite = Box<dyn FnOnce(&rusqlite::Connection) -> rusqlite::Result<()> + Send>;
pub type HostRead =
    Box<dyn FnOnce(&rusqlite::Connection) -> rusqlite::Result<Vec<scopes::ScopeRow>> + Send>;

/// What the keeper needs from the daemon. Implemented in daemon/runtime.
pub trait ResourceHost: Send + Sync + 'static {
    /// The project of an agent's mission, None if it has none.
    fn agent_project(&self, agent_id: &str) -> Option<String>;
    /// Every project with a stored limit: the newest committed wish.
    fn wishes(&self) -> BTreeMap<String, ProjectLimit>;
    /// Runs `write` in one writer transaction; Ok only after it is committed.
    fn write<'a>(&'a self, write: HostWrite) -> HostFuture<'a, ()>;
    /// Reads committed rows.
    fn scopes<'a>(&'a self, read: HostRead) -> HostFuture<'a, Vec<scopes::ScopeRow>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    Session {
        agent_id: String,
    },
    /// Runs inside akortd and starts no process.
    InProcess {
        agent_id: String,
    },
    Verify {
        project_id: String,
        attempt_id: String,
        generation: u64,
        index: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermitError {
    ProjectUnknown,
    Refused(String),
}

impl std::fmt::Display for PermitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProjectUnknown => f.write_str("the project of this launch is unknown"),
            Self::Refused(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for PermitError {}

/// What a successful probe leaves behind.
#[derive(Clone)]
pub struct Support {
    pub tools: Arc<probe::Tools>,
    pub names: slices::Names,
    pub slices: Arc<dyn slices::SliceFs>,
    pub pool_bytes: u64,
}

/// One per akortd, shared by the policy, the harness, the verify worker and the RPC handler.
pub struct Resources {
    support: Result<Support, Unavailable>,
    placements: Placements,
    keeper: keeper::Mailbox,
}

impl Resources {
    /// Runs the boot probe (5 s at most). Never fails: the result is kept as the capability. Blocks.
    pub fn probe(state_dir: &Path, cgroup_delegated: bool) -> Arc<Self> {
        Self::with(probe::run(state_dir, cgroup_delegated))
    }

    /// Resources over a given probe result, so tests can bring a fake [`slices::SliceFs`].
    pub fn with(support: Result<Support, Unavailable>) -> Arc<Self> {
        let tools = support.as_ref().ok().map(|support| support.tools.clone());
        Arc::new(Self {
            placements: Placements::new(tools),
            support,
            keeper: keeper::Mailbox::default(),
        })
    }

    pub fn support(&self) -> Result<&Support, &Unavailable> {
        self.support.as_ref()
    }

    pub fn capability(&self) -> Result<(), &Unavailable> {
        self.support().map(|_| ())
    }

    pub fn placements(&self) -> Placements {
        self.placements.clone()
    }

    /// Once, after the store is open and before anything launches: starts the keeper and awaits its first pass.
    pub async fn start(self: &Arc<Self>, host: Arc<dyn ResourceHost>) -> Result<(), String> {
        keeper::start(self, host).await
    }

    /// One permit per launch attempt step. Commits the row first.
    pub async fn permit(&self, who: Launch) -> Result<Permit, PermitError> {
        keeper::permit(self, who).await
    }

    /// Tell the keeper that stored settings changed. Coalesces.
    pub fn wishes_changed(&self) {
        keeper::wishes_changed(self);
    }

    /// Something ended, so "waiting" states are tried again.
    pub fn ended(&self) {
        keeper::ended(self);
    }

    /// 0 where limits are unavailable.
    pub fn pool_bytes(&self) -> u64 {
        self.support().map_or(0, |support| support.pool_bytes)
    }

    pub fn project_states(&self) -> BTreeMap<String, ProjectState> {
        keeper::project_states(self)
    }

    /// Everything `UpdateProject` can refuse for good; Err is the sentence shown to the owner, with the numbers.
    pub fn check_wish(
        &self,
        project_id: &str,
        wish: ProjectLimit,
        others: &BTreeMap<String, ProjectLimit>,
    ) -> Result<(), String> {
        match self.support() {
            Ok(support) => limits::check_wish(support.pool_bytes, project_id, wish, others),
            Err(_) if wish == ProjectLimit::default() => Ok(()),
            Err(unavailable) => Err(unavailable.to_string()),
        }
    }

    /// `SessionScopes` for Wave A's proof.
    pub fn sessions(self: &Arc<Self>) -> Arc<dyn SessionScopes> {
        scopes::sessions(self)
    }
}
