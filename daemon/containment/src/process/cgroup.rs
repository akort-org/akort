//! Lease cgroup v2 scopes `<delegated>/leases/<lease_id>-<seq>` (hook H7): grant-time coverage, the post-commit
//! `mkdir`, launch reservations and the `cgroup.kill` → unpopulated → `rmdir` loop that lets a revocation auto-release.
//! One [`ScopeFs`] over the current delegated root is the only authority that opens, joins or removes a scope.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

#[cfg(unix)]
pub type ProcsFd = std::os::fd::OwnedFd;

#[cfg(not(unix))]
#[derive(Debug, Default)]
pub struct ProcsFd(());

use akort_daemon_kernel::session::{self, HandleState, LaunchMarker};
use akort_proto::v1;
use serde::{Deserialize, Serialize};

use super::session_proof::{self, NoSessionScopes, SessionScopes};
use super::{holder_agents, holder_processes, ownership_revision};
pub use crate::outbox::KIND_LEASE_SCOPE;
use crate::state::{
    DaemonState, HeldSandboxes, InternalState, LeaseScope, LeaseScopeState, ScopeParent,
};
use crate::storage::Tx;

#[cfg(target_os = "linux")]
const LEASES_DIR: &str = "leases";

/// What a revocation's bump tx pins of the scope: its id and the holder's ownership revision at the bump.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeFence {
    pub scope_id: String,
    pub ownership_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    pub parent: ScopeParent,
    /// The name already existed: an unowned directory, never joined, killed or covered.
    pub preexisting: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    /// `rmdir` succeeded, or `openat(leases, scope)` under the verified original `leases` is `ENOENT`.
    Gone,
    /// `leases` under the current root is missing or another directory: nothing is provable here.
    ForeignParent,
    /// A process is still in the scope and nothing was touched; the revocation retries.
    Busy,
    /// Transient (kill, wait or `rmdir` failed); the revocation retries.
    Failed(String),
}

pub type RemovalFuture<'a> = Pin<Box<dyn Future<Output = Removal> + Send + 'a>>;

/// The current delegated cgroup v2 subtree; every operation reopens `leases` beneath it and checks `parent`.
pub trait ScopeFs: Send + Sync {
    /// `mkdir <root>/leases/<scope_id>`; `Err` when there is no delegated subtree.
    fn create(&self, scope_id: &str) -> Result<Created, String>;

    /// Kills every process in the scope and removes it.
    fn remove<'a>(&'a self, parent: &'a ScopeParent, scope_id: &'a str) -> RemovalFuture<'a>;

    /// Removes the scope only if it is empty, with one plain `rmdir`: never kills. For a lease that moved.
    fn remove_if_empty(&self, _parent: &ScopeParent, _scope_id: &str) -> Removal {
        Removal::Failed("this scope authority cannot remove an empty scope".to_owned())
    }

    /// The kernel groups sessions run in, for a proof without a lease scope.
    fn sessions(&self) -> &dyn SessionScopes {
        &NoSessionScopes
    }

    /// The scope's `cgroup.procs` for a join (L11b opens it before fork and hands the fd to the launcher).
    fn open_procs(&self, parent: &ScopeParent, scope_id: &str) -> std::io::Result<ProcsFd>;
}

/// No delegated subtree: scopes are never made, so every revocation stays Owner-confirm.
#[derive(Debug, Default, Clone, Copy)]
pub struct Undelegated;

impl ScopeFs for Undelegated {
    fn create(&self, _scope_id: &str) -> Result<Created, String> {
        Err("undelegated".to_owned())
    }

    fn remove<'a>(&'a self, _parent: &'a ScopeParent, _scope_id: &'a str) -> RemovalFuture<'a> {
        Box::pin(async { Removal::ForeignParent })
    }

    fn remove_if_empty(&self, _parent: &ScopeParent, _scope_id: &str) -> Removal {
        Removal::ForeignParent
    }

    fn open_procs(&self, _parent: &ScopeParent, _scope_id: &str) -> std::io::Result<ProcsFd> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Scopes on a real cgroup v2 mount rooted at a delegated directory the daemon owns.
#[derive(Debug, Clone)]
pub struct CgroupFs {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    root: PathBuf,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    deadline: std::time::Duration,
}

impl CgroupFs {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            deadline: std::time::Duration::from_secs(10),
        }
    }
}

/// This process's own cgroup v2 directory when it is writable by us (a delegated scope), for tests and tooling.
#[cfg(target_os = "linux")]
pub fn self_delegated_root() -> Option<PathBuf> {
    let line = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let relative = line.lines().find_map(|line| line.strip_prefix("0::"))?;
    let dir = std::path::Path::new("/sys/fs/cgroup").join(relative.trim_start_matches('/'));
    let writable = rustix::fs::access(&dir, rustix::fs::Access::WRITE_OK).is_ok()
        && rustix::fs::access(dir.join("cgroup.procs"), rustix::fs::Access::WRITE_OK).is_ok();
    (writable && real::is_cgroup2(&dir)).then_some(dir)
}

#[cfg(not(target_os = "linux"))]
pub fn self_delegated_root() -> Option<PathBuf> {
    None
}

#[cfg(target_os = "linux")]
impl ScopeFs for CgroupFs {
    fn create(&self, scope_id: &str) -> Result<Created, String> {
        real::create(&self.root, scope_id)
    }

    fn remove<'a>(&'a self, parent: &'a ScopeParent, scope_id: &'a str) -> RemovalFuture<'a> {
        Box::pin(real::remove(&self.root, parent, scope_id, self.deadline))
    }

    fn remove_if_empty(&self, parent: &ScopeParent, scope_id: &str) -> Removal {
        real::remove_if_empty(&self.root, parent, scope_id)
    }

    fn open_procs(&self, parent: &ScopeParent, scope_id: &str) -> std::io::Result<ProcsFd> {
        real::open_procs(&self.root, parent, scope_id)
    }
}

#[cfg(not(target_os = "linux"))]
impl ScopeFs for CgroupFs {
    fn create(&self, _scope_id: &str) -> Result<Created, String> {
        Err("unsupported: cgroup v2 scopes require Linux".to_owned())
    }

    fn remove<'a>(&'a self, _parent: &'a ScopeParent, _scope_id: &'a str) -> RemovalFuture<'a> {
        Box::pin(async { Removal::ForeignParent })
    }

    fn remove_if_empty(&self, _parent: &ScopeParent, _scope_id: &str) -> Removal {
        Removal::ForeignParent
    }

    fn open_procs(&self, _parent: &ScopeParent, _scope_id: &str) -> std::io::Result<ProcsFd> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "cgroup v2 scopes require Linux",
        ))
    }
}

/// Moves the calling process into the scope through a `cgroup.procs` fd from [`ScopeFs::open_procs`]; one `write(2)`.
#[cfg(target_os = "linux")]
pub fn join_current(procs: impl rustix::fd::AsFd) -> std::io::Result<()> {
    rustix::io::write(procs, b"0")?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn join_current(_procs: ProcsFd) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "cgroup v2 join requires Linux",
    ))
}

#[cfg(target_os = "linux")]
mod real {
    use std::io::ErrorKind;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::path::Path;
    use std::time::Duration;

    use rustix::fd::AsFd;
    use rustix::fs::{AtFlags, Mode, OFlags};
    use rustix::io::Errno;
    use tokio::io::unix::AsyncFd;

    use super::{Created, LEASES_DIR, Removal, ScopeParent};

    const DIR: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    const CGROUP2_SUPER_MAGIC: u64 = 0x6367_7270;

    fn on_cgroup2(fd: impl AsFd) -> bool {
        rustix::fs::fstatfs(fd).is_ok_and(|fs| fs.f_type as u64 == CGROUP2_SUPER_MAGIC)
    }

    pub(super) fn is_cgroup2(dir: &Path) -> bool {
        rustix::fs::open(dir, DIR, Mode::empty()).is_ok_and(on_cgroup2)
    }

    fn open_root(root: &Path) -> Result<OwnedFd, String> {
        let fd =
            rustix::fs::open(root, DIR, Mode::empty()).map_err(|e| format!("open root: {e}"))?;
        if !on_cgroup2(&fd) {
            return Err(format!("{} is not cgroup v2", root.display()));
        }
        Ok(fd)
    }

    /// `leases` beneath the current root, only when it is the directory `parent` pinned.
    fn open_leases(root: &Path, parent: &ScopeParent) -> std::io::Result<OwnedFd> {
        let root = open_root(root).map_err(std::io::Error::other)?;
        let fd = rustix::fs::openat(&root, LEASES_DIR, DIR, Mode::empty())?;
        let stat = rustix::fs::fstat(&fd)?;
        if (stat.st_dev, stat.st_ino) != (parent.dev, parent.ino) || !on_cgroup2(&fd) {
            return Err(std::io::Error::other(
                "leases is not the recorded directory under the current root",
            ));
        }
        Ok(fd)
    }

    pub(super) fn open_procs(
        root: &Path,
        parent: &ScopeParent,
        scope_id: &str,
    ) -> std::io::Result<OwnedFd> {
        let leases = open_leases(root, parent)?;
        let scope = rustix::fs::openat(&leases, scope_id, DIR, Mode::empty())?;
        let procs = OFlags::WRONLY | OFlags::CLOEXEC;
        Ok(rustix::fs::openat(
            &scope,
            "cgroup.procs",
            procs,
            Mode::empty(),
        )?)
    }

    pub(super) fn create(root: &Path, scope_id: &str) -> Result<Created, String> {
        let fail = |what: &str, err: Errno| format!("{what}: {err}");
        let root_fd = open_root(root)?;
        match rustix::fs::mkdirat(&root_fd, LEASES_DIR, Mode::from_raw_mode(0o755)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(err) => return Err(fail("mkdir leases", err)),
        }
        let leases = rustix::fs::openat(&root_fd, LEASES_DIR, DIR, Mode::empty())
            .map_err(|e| fail("open leases", e))?;
        if !on_cgroup2(&leases) {
            return Err("leases is not cgroup v2".to_owned());
        }
        let stat = rustix::fs::fstat(&leases).map_err(|e| fail("stat leases", e))?;
        let preexisting = match rustix::fs::mkdirat(&leases, scope_id, Mode::from_raw_mode(0o755)) {
            Ok(()) => false,
            Err(Errno::EXIST) => true,
            Err(err) => return Err(fail("mkdir scope", err)),
        };
        Ok(Created {
            parent: ScopeParent {
                dev: stat.st_dev,
                ino: stat.st_ino,
            },
            preexisting,
        })
    }

    fn populated(scope: &OwnedFd) -> Result<bool, String> {
        use std::io::Read;
        let flags = OFlags::RDONLY | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(scope, "cgroup.events", flags, Mode::empty())
            .map_err(|e| format!("open cgroup.events: {e}"))?;
        let mut events = String::new();
        std::fs::File::from(fd)
            .read_to_string(&mut events)
            .map_err(|e| format!("read cgroup.events: {e}"))?;
        events
            .lines()
            .find_map(|line| line.strip_prefix("populated "))
            .map(|value| value.trim() != "0")
            .ok_or_else(|| "cgroup.events has no populated key".to_owned())
    }

    fn kill(scope: &OwnedFd) -> Result<(), String> {
        let flags = OFlags::WRONLY | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(scope, "cgroup.kill", flags, Mode::empty())
            .map_err(|e| format!("open cgroup.kill: {e}"))?;
        rustix::io::write(&fd, b"1").map_err(|e| format!("write cgroup.kill: {e}"))?;
        Ok(())
    }

    /// Waits on inotify `IN_MODIFY` of the open scope's `cgroup.events` until it reports `populated 0`.
    async fn wait_unpopulated(
        scope: &OwnedFd,
        deadline: tokio::time::Instant,
    ) -> Result<(), String> {
        use rustix::fs::inotify;
        let watch = inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)
            .map_err(|e| format!("inotify_init: {e}"))?;
        let events = format!("/proc/self/fd/{}/cgroup.events", scope.as_raw_fd());
        inotify::add_watch(&watch, events.as_str(), inotify::WatchFlags::MODIFY)
            .map_err(|e| format!("inotify_add_watch: {e}"))?;
        // `register` is `unsafe` (forbidden here); the AsyncFd owns this OwnedFd, so its fd stays valid.
        #[allow(deprecated)]
        let watch = AsyncFd::new(watch).map_err(|e| format!("register inotify: {e}"))?;
        let mut buf = [0u8; 1024];
        while populated(scope)? {
            let mut ready = tokio::time::timeout_at(deadline, watch.readable())
                .await
                .map_err(|_| "scope still populated at the deadline".to_owned())?
                .map_err(|e| format!("inotify wait: {e}"))?;
            while rustix::io::read(watch.get_ref(), &mut buf).is_ok() {}
            ready.clear_ready();
        }
        Ok(())
    }

    pub(super) fn remove_if_empty(root: &Path, parent: &ScopeParent, scope_id: &str) -> Removal {
        match open_leases(root, parent) {
            Ok(leases) => rmdir_if_empty(&leases, scope_id),
            // Another or a missing `leases` is foreign; any other OS error says nothing yet.
            Err(err) if err.raw_os_error().is_some() && err.kind() != ErrorKind::NotFound => {
                Removal::Failed(format!("open leases: {err}"))
            }
            Err(_) => Removal::ForeignParent,
        }
    }

    /// The kernel orders this against a join: a process that got in first makes it `EBUSY`, a later one is refused.
    pub(super) fn rmdir_if_empty(leases: impl AsFd, scope_id: &str) -> Removal {
        match rustix::fs::unlinkat(leases, scope_id, AtFlags::REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => Removal::Gone,
            Err(Errno::BUSY | Errno::NOTEMPTY) => Removal::Busy,
            Err(err) => Removal::Failed(format!("rmdir scope: {err}")),
        }
    }

    pub(super) async fn remove(
        root: &Path,
        parent: &ScopeParent,
        scope_id: &str,
        limit: Duration,
    ) -> Removal {
        let Ok(leases) = open_leases(root, parent) else {
            return Removal::ForeignParent;
        };
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let scope = match rustix::fs::openat(&leases, scope_id, DIR, Mode::empty()) {
                Ok(scope) => scope,
                Err(Errno::NOENT) => return Removal::Gone,
                Err(err) => return Removal::Failed(format!("open scope: {err}")),
            };
            if let Err(err) = kill(&scope) {
                return Removal::Failed(err);
            }
            if let Err(err) = wait_unpopulated(&scope, deadline).await {
                return Removal::Failed(err);
            }
            drop(scope);
            match rustix::fs::unlinkat(&leases, scope_id, AtFlags::REMOVEDIR) {
                Ok(()) | Err(Errno::NOENT) => return Removal::Gone,
                Err(Errno::BUSY) if tokio::time::Instant::now() < deadline => {}
                Err(err) => return Removal::Failed(format!("rmdir scope: {err}")),
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod rmdir_tests;

/// The durable key of one admitted process identity; a process ref alone is reused across launches.
pub fn member_key(pid: u32, start_identity: &str) -> String {
    format!("{pid}:{start_identity}")
}

/// Every non-removed scope of a live lease whose holder binds `agent_id`.
fn agent_scopes(state: &DaemonState, agent_id: &str) -> Vec<String> {
    state
        .internal
        .lease_scopes
        .iter()
        .filter(|(lease_id, scope)| {
            scope.state != LeaseScopeState::Removed
                && state.get::<v1::Lease>(lease_id).is_some_and(|lease| {
                    holder_agents(state, &lease.holder_id)
                        .iter()
                        .any(|a| a == agent_id)
                })
        })
        .map(|(lease_id, _)| lease_id.clone())
        .collect()
}

/// The grant's coverage proof still holds: the lease has not moved to another owner, and no other live scope binds
/// any of the holder's current agents (a reassignment can create an overlap the grant never saw).
pub(crate) fn coverage_holds(state: &DaemonState, lease_id: &str) -> bool {
    let (Some(scope), Some(lease)) = (
        state.internal.lease_scopes.get(lease_id),
        state.get::<v1::Lease>(lease_id),
    ) else {
        return false;
    };
    scope.covered
        && session_proof::unmoved(state, lease_id)
        && holder_agents(state, &lease.holder_id).iter().all(|agent| {
            agent_scopes(state, agent)
                .iter()
                .all(|other| other == lease_id)
        })
}

/// No launch of `agents` is live, authorized-but-unspawned, or unknown: every session row is cold and idle.
fn sessions_cold(tx: &Tx, agents: &[String]) -> bool {
    agents.iter().all(|agent| {
        session::list_for_agent(tx.sql, agent).is_ok_and(|handles| {
            handles.iter().all(|handle| {
                matches!(handle.state, HandleState::Closed | HandleState::Hibernated)
                    && handle.launch_marker == LaunchMarker::Idle
            })
        })
    })
}

/// Records a new lease's scope in its grant tx and stages the post-commit `mkdir`. Covered only when the holder and
/// every lane owner have zero processes, launches and unknowns, and no other live scope shares one of them; the
/// proof is bound to the holder's ownership revision at this grant.
pub(crate) fn grant_scope(tx: &mut Tx, lease_id: &str, holder_id: &str) {
    let agents = holder_agents(tx.state(), holder_id);
    let mut covered =
        holder_processes(tx.state(), holder_id).is_empty() && sessions_cold(tx, &agents);
    let overlapping: Vec<String> = agents
        .iter()
        .flat_map(|agent| agent_scopes(tx.state(), agent))
        .filter(|other| other != lease_id)
        .collect();
    for other in &overlapping {
        if let Some(scope) = tx.internal().lease_scopes.get_mut(other) {
            scope.covered = false;
            covered = false;
        }
    }
    let granted_revision = ownership_revision(tx.state(), holder_id);
    let held = session_proof::held_sessions(tx, &agents);
    let sandboxes = match held {
        Some(_) => HeldSandboxes::Pending,
        None => HeldSandboxes::Incomplete,
    };
    let seq = tx.next_id("scope");
    let scope_id = format!("{lease_id}-{}", seq.trim_start_matches("scope-"));
    tx.internal().lease_scopes.insert(
        lease_id.to_owned(),
        LeaseScope {
            scope_id: scope_id.clone(),
            state: LeaseScopeState::Active,
            created: true,
            covered,
            granted_revision,
            parent: None,
            reservations: Default::default(),
            members: Default::default(),
            granted_agents: agents,
            moved: false,
            sandboxes,
        },
    );
    let granted = session_proof::GrantedScope {
        scope_id: scope_id.clone(),
        held,
    };
    tx.enqueue(
        format!("{KIND_LEASE_SCOPE}:{scope_id}"),
        KIND_LEASE_SCOPE,
        ("leases", lease_id),
        serde_json::to_vec(&granted).unwrap_or_default(),
    );
}

/// `AdoptAgent` gave the lane to another agent: its live leases count as moved for good.
pub fn lane_adopted(tx: &mut Tx, node_id: &str) {
    let leases = tx.rows::<v1::Lease>().iter();
    let held: Vec<String> = leases
        .filter(|(_, lease)| lease.holder_id == node_id)
        .map(|(lease_id, _)| lease_id.clone())
        .collect();
    for lease_id in held {
        if let Some(scope) = tx.internal().lease_scopes.get_mut(&lease_id) {
            scope.moved = true;
        }
    }
}

/// Active → Withdrawn (no new reservations or `mkdir`); the pin a revocation carries, unless the scope is gone.
pub(crate) fn withdraw(tx: &mut Tx, lease_id: &str, holder_id: &str) -> Option<ScopeFence> {
    let ownership_revision = ownership_revision(tx.state(), holder_id);
    let scope = tx.internal().lease_scopes.get_mut(lease_id)?;
    if scope.state == LeaseScopeState::Active {
        scope.state = LeaseScopeState::Withdrawn;
    }
    (scope.state != LeaseScopeState::Removed).then(|| ScopeFence {
        scope_id: scope.scope_id.clone(),
        ownership_revision,
    })
}

/// The lease is gone: a removed scope's reservations and members are dead or unjoinable.
pub(crate) fn settle(tx: &mut Tx, lease_id: &str) {
    if let Some(scope) = tx.internal().lease_scopes.get_mut(lease_id)
        && scope.state == LeaseScopeState::Removed
    {
        scope.reservations.clear();
        scope.members.clear();
    }
}

fn pending_create(internal: &InternalState, lease_id: &str, scope_id: &str) -> bool {
    internal.lease_scopes.get(lease_id).is_some_and(|scope| {
        scope.scope_id == scope_id
            && scope.created
            && scope.parent.is_none()
            && scope.state == LeaseScopeState::Active
    })
}

/// The post-commit `mkdir`, run inside the worker's tx so it is atomic with the Active check: never after a
/// withdrawal, never for a scope made before. A name collision stays unparented (never joined or killed) and
/// uncovered. Returns the effect outcome.
#[doc(hidden)]
pub fn make_in_tx(tx: &mut Tx, fs: &dyn ScopeFs, lease_id: &str, scope_id: &str) -> &'static str {
    if !pending_create(tx.internal_ref(), lease_id, scope_id) {
        return "skipped";
    }
    let made = fs.create(scope_id);
    let Some(scope) = tx.internal().lease_scopes.get_mut(lease_id) else {
        return "skipped";
    };
    match made {
        Err(_) => "unmade",
        Ok(created) if created.preexisting => {
            scope.covered = false;
            "collided"
        }
        Ok(created) => {
            scope.parent = Some(created.parent);
            "created"
        }
    }
}

/// A launch L11b may join into a scope: open its `cgroup.procs` through the same [`ScopeFs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinTarget {
    pub lease_id: String,
    pub scope_id: String,
    pub parent: ScopeParent,
}

/// Authorizes `attempt_id` of `agent_id` to join its one Active, made, still-covered scope. A launch that cannot
/// join (`!joinable`, e.g. a multiplexed shared host), several scopes, a scope not made, or a voided coverage proof
/// uncovers them and returns `None`.
pub fn reserve(
    tx: &mut Tx,
    agent_id: &str,
    attempt_id: &str,
    joinable: bool,
) -> Option<JoinTarget> {
    session_proof::void_sandboxes(tx, agent_id);
    let active: Vec<String> = agent_scopes(tx.state(), agent_id)
        .into_iter()
        .filter(|lease_id| {
            tx.internal_ref()
                .lease_scopes
                .get(lease_id)
                .is_some_and(|scope| scope.state == LeaseScopeState::Active)
        })
        .collect();
    let valid = matches!(active.as_slice(), [one] if coverage_holds(tx.state(), one));
    let internal = tx.internal();
    if let [lease_id] = active.as_slice()
        && joinable
        && valid
        && let Some(scope) = internal.lease_scopes.get_mut(lease_id)
        && let Some(parent) = scope.parent.clone()
    {
        scope.reservations.insert(attempt_id.to_owned());
        return Some(JoinTarget {
            lease_id: lease_id.clone(),
            scope_id: scope.scope_id.clone(),
            parent,
        });
    }
    for lease_id in &active {
        if let Some(scope) = internal.lease_scopes.get_mut(lease_id) {
            scope.covered = false;
        }
    }
    None
}

/// The tx that records the joined process moves its reservation to the exact identity it launched as; `false` (and no
/// write) when no Active scope still holds the reservation: a withdrawal or revocation voided the authorization.
pub fn admit(tx: &mut Tx, attempt_id: &str, process: &v1::OwnedProcess) -> bool {
    let key = member_key(process.pid, &process.start_identity);
    let Some(scope) = tx.internal().lease_scopes.values_mut().find(|scope| {
        scope.state == LeaseScopeState::Active && scope.reservations.contains(attempt_id)
    }) else {
        return false;
    };
    scope.reservations.remove(attempt_id);
    scope.members.insert(key);
    true
}

/// A launch's durable scope authorization: its reservation (`attempt_id`) or admitted identity ([`member_key`]) is
/// held by an Active scope. Withdrawal, removal or settlement by a revocation voids it, even after the lease is gone.
pub fn authorized(state: &DaemonState, id: &str) -> bool {
    state.internal.lease_scopes.values().any(|scope| {
        scope.state == LeaseScopeState::Active
            && (scope.reservations.contains(id) || scope.members.contains(id))
    })
}

/// An unresolved launch (no acknowledgement, an error, a rejected binding) may run outside its pinned scope: uncover
/// that exact scope in any state and keep the reservation, so its revocation needs the Owner.
pub fn invalidate(tx: &mut Tx, attempt_id: &str) {
    for scope in tx.internal().lease_scopes.values_mut() {
        if scope.reservations.contains(attempt_id) {
            scope.covered = false;
        }
    }
}

/// A launch that cannot keep its tree in a scope (shared host, uncontained) uncovers every live scope of the agent,
/// Withdrawn ones included, in a tx before it may start anything.
pub fn uncover_agent(tx: &mut Tx, agent_id: &str) {
    session_proof::void_sandboxes(tx, agent_id);
    for lease_id in agent_scopes(tx.state(), agent_id) {
        if let Some(scope) = tx.internal().lease_scopes.get_mut(&lease_id) {
            scope.covered = false;
        }
    }
}

/// A join error or an unstarted launch drops its reservation.
pub fn revert(tx: &mut Tx, attempt_id: &str) {
    for scope in tx.internal().lease_scopes.values_mut() {
        scope.reservations.remove(attempt_id);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::BufRead;
    use std::path::Path;

    use super::*;

    /// A scratch delegated root under this process's own cgroup, removed on drop.
    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir(self.0.join(LEASES_DIR));
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    /// `None` (logged skip) only without a delegated subtree; with one, failing to make scratch fails the test.
    fn scratch(name: &str) -> Option<Scratch> {
        let Some(root) = self_delegated_root() else {
            akort_daemon_kernel::test_support::without_rig(
                "no writable delegated cgroup v2 subtree",
            );
            return None;
        };
        let dir = root.join(format!("akort-test-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("delegated scratch root");
        Some(Scratch(dir))
    }

    fn joined_tree(
        dir: &Path,
    ) -> std::thread::JoinHandle<std::io::Result<std::process::ExitStatus>> {
        let mut child = std::process::Command::new("sh")
            .args([
                "-c",
                "echo 0 > \"$1/cgroup.procs\" || exit 1; sleep 300 & echo joined; exec sleep 300",
                "sh",
            ])
            .arg(dir)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().expect("stdout"))
            .read_line(&mut line)
            .expect("joined");
        assert_eq!(line.trim(), "joined");
        std::thread::spawn(move || child.wait())
    }

    #[tokio::test]
    async fn kill_until_unpopulated_then_rmdir() {
        let Some(scratch) = scratch("kill") else {
            return;
        };
        let fs = CgroupFs::new(&scratch.0);
        let scope_id = "lease-1-000001";
        let created = fs.create(scope_id).expect("mkdir scope");
        assert!(!created.preexisting);
        let dir = scratch.0.join(LEASES_DIR).join(scope_id);
        let reaper = joined_tree(&dir);
        let listed = std::fs::read_to_string(dir.join("cgroup.procs")).expect("procs");
        assert!(!listed.trim().is_empty(), "the tree runs inside the scope");
        // Pinned before the kill: a late join through it must be refused once the scope is gone.
        let pinned = fs.open_procs(&created.parent, scope_id).expect("procs fd");

        assert_eq!(fs.remove(&created.parent, scope_id).await, Removal::Gone);
        assert!(reaper.join().expect("reaper").is_ok());
        assert!(!dir.exists());
        let mut late = std::process::Command::new("sleep")
            .arg("300")
            .spawn()
            .expect("late");
        let joined = rustix::io::write(&pinned, late.id().to_string().as_bytes());
        late.kill().expect("kill late");
        late.wait().expect("reap late");
        assert!(
            joined.is_err(),
            "a late join into a removed scope is refused"
        );
        assert_eq!(
            fs.remove(&created.parent, scope_id).await,
            Removal::Gone,
            "ENOENT under the original leases proves removal"
        );
        let foreign = ScopeParent {
            ino: created.parent.ino + 1,
            ..created.parent.clone()
        };
        assert_eq!(fs.remove(&foreign, scope_id).await, Removal::ForeignParent);
    }

    #[tokio::test]
    async fn a_pin_from_another_delegation_never_reaches_its_scope() {
        let (Some(old), Some(current)) = (scratch("old-root"), scratch("current-root")) else {
            return;
        };
        let scope_id = "lease-2-000002";
        let earlier = CgroupFs::new(&old.0);
        let created = earlier.create(scope_id).expect("mkdir under the old root");
        let dir = old.0.join(LEASES_DIR).join(scope_id);
        let reaper = joined_tree(&dir);

        let now = CgroupFs::new(&current.0);
        assert!(
            now.open_procs(&created.parent, scope_id).is_err(),
            "no join"
        );
        assert_eq!(
            now.remove(&created.parent, scope_id).await,
            Removal::ForeignParent,
            "no kill and no ENOENT proof outside the current root"
        );
        assert!(dir.is_dir(), "the old tree was never touched");
        assert_eq!(
            earlier.remove(&created.parent, scope_id).await,
            Removal::Gone
        );
        assert!(reaper.join().expect("reaper").is_ok());
        let _ = std::fs::remove_dir(current.0.join(LEASES_DIR));
    }

    #[test]
    fn create_reports_a_name_collision() {
        let Some(scratch) = scratch("collide") else {
            return;
        };
        let fs = CgroupFs::new(&scratch.0);
        let first = fs.create("lease-3-000003").expect("mkdir");
        let again = fs.create("lease-3-000003").expect("EEXIST");
        assert!(!first.preexisting && again.preexisting);
        assert!(fs.open_procs(&first.parent, "lease-3-000003").is_ok());
        std::fs::remove_dir(scratch.0.join(LEASES_DIR).join("lease-3-000003")).expect("rmdir");
    }
}
