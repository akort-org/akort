//! S7 per-run cgroup launcher: delegated leaf, shim ready/gate handshake, inotify exit proof, terminate.
//!
//! The shim argv is `akortd __lane-shim <cgroup> <gate> <fsize|-> <nofile|-> <flag> -- <argv>`. `<gate>`
//! names an abstract unix socket carrying both the ready ack and the gate byte: std cannot hand extra
//! fds to a child without `unsafe`, and the daemon admits only the peer whose `SO_PEERCRED` pid is the shim.

use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::Duration;

use tokio::process::Child;

#[cfg(unix)]
pub type PidHandle = std::os::fd::OwnedFd;
#[cfg(not(unix))]
#[derive(Debug)]
pub struct PidHandle(());

use sys::{GateConn, GateListener};

#[cfg(any(test, feature = "mesh-test-hooks"))]
use super::failpoint::Point;
use super::{BootClock, MeshRuntime, ProcIdentity, ProcState};
use crate::Io;
use crate::containment::{
    ContainedChild, ContainmentError, ContainmentMode, ContainmentPolicy, PendingLaunch, SpawnIo,
    WorkerSandboxSpec, spawn_contained,
};
use crate::error::DaemonError;

#[cfg(target_os = "linux")]
const CGROUP_FS: &str = "/sys/fs/cgroup";
#[cfg(target_os = "linux")]
const LEAF: &str = "akortd-leaf";
#[cfg(target_os = "linux")]
const RUNS: &str = "akortd-runs";
#[cfg(target_os = "linux")]
const CONTROLLERS: [&str; 3] = ["memory", "pids", "cpu"];
const SHIM_ARG: &str = "__lane-shim";
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const TERM_GRACE: Duration = Duration::from_secs(5);
const GATE_WRITE_DEADLINE: Duration = Duration::from_secs(1);
const EXIT_NO_EXEC: u8 = 75;
const HOLD_FLAG: &str = "hold";

fn containment(message: impl std::fmt::Display) -> DaemonError {
    DaemonError::Containment(message.to_string())
}

/// Persists each `ProcIdentity` transition into the caller's table (`*_sandbox_*`, `promotion_*`).
pub trait ProcLedger: Send + Sync {
    fn record<'a>(&'a self, identity: &'a ProcIdentity) -> Io<'a, Result<(), DaemonError>>;

    /// Commits the `running` record before the gate byte; the default holds no gate lock (G3) and no lease.
    fn release_gate<'a>(
        &'a self,
        running: &'a ProcIdentity,
    ) -> Io<'a, Result<GatePermit, DaemonError>> {
        Box::pin(async move {
            self.record(running).await?;
            Ok(GatePermit {
                guard: None,
                lease_until_ms: None,
                written: Arc::default(),
            })
        })
    }
}

/// The right to write one gate byte: held from the `running` record until the byte is written or aborted.
pub struct GatePermit {
    pub guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    /// The lease the `running` record committed; the decisive check aborts at or past it.
    pub lease_until_ms: Option<i64>,
    /// Set once the byte is written, so a racing cancel can tell a run that may exec from one that never will.
    pub written: Arc<AtomicBool>,
}

/// cgroup v2 limits for one run, plus the rlimits the shim applies before exec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunLimits {
    pub memory_bytes: u64,
    pub pids: u32,
    pub cpu_millicores: u32,
    pub fsize_bytes: Option<u64>,
    pub nofile: Option<u64>,
}

/// The delegated subtree: the daemon lives in `akortd-leaf`, run cgroups under `akortd-runs`.
/// The enclosing systemd unit needs `Delegate=yes` and `OOMPolicy=continue` (the default `stop`
/// tears down the whole unit, daemon included, when one run OOMs), with akortd its only member:
/// setup refuses any other pid outside `akortd-runs` and never migrates one.
/// Only `akortd --mesh-lanes` (and in-process gates) call [`CgroupRoot::ensure`], before anything is
/// spawned; every launch and contained-git path uses [`CgroupRoot::get`], which never sets up lazily,
/// so without the flag origin dispatch and peer lanes alike are refused with `Containment`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupRoot {
    pub root: PathBuf,
    pub runs: PathBuf,
}

#[cfg(target_os = "linux")]
static ROOT: OnceLock<Result<CgroupRoot, String>> = OnceLock::new();

pub const MESH_LANES_DISABLED: &str = "mesh lanes are disabled: start akortd with --mesh-lanes, as the sole \
member of a systemd unit with Delegate=yes and OOMPolicy=continue";

#[cfg(target_os = "linux")]
impl CgroupRoot {
    /// Step 0, once per process; without exclusive delegation every launch is refused (no fallback).
    /// Tests need the same exclusivity, so each test binary gets its own scope via
    /// `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='systemd-run --user --scope --quiet -p Delegate=yes -p MemoryMax=4G -p MemorySwapMax=0 -p OOMPolicy=continue --'`.
    pub fn ensure() -> Result<&'static CgroupRoot, DaemonError> {
        ROOT.get_or_init(|| Self::setup().map_err(|error| error.to_string()))
            .as_ref()
            .map_err(|error| containment(format!("cgroup v2 delegation unavailable: {error}")))
    }

    /// The root `ensure` set up; refused when this process never enabled mesh lanes.
    pub fn get() -> Result<&'static CgroupRoot, DaemonError> {
        match ROOT.get() {
            Some(root) => root
                .as_ref()
                .map_err(|error| containment(format!("cgroup v2 delegation unavailable: {error}"))),
            None => Err(containment(MESH_LANES_DISABLED)),
        }
    }

    fn setup() -> Result<Self, DaemonError> {
        let own = own_cgroup()?;
        let root = match own.file_name() {
            Some(name) if name == LEAF => own.parent().map(Path::to_path_buf).unwrap_or(own),
            _ => own,
        };
        let available = std::fs::read_to_string(root.join("cgroup.controllers"))?;
        if let Some(missing) = CONTROLLERS
            .iter()
            .find(|c| !available.split_whitespace().any(|a| a == **c))
        {
            return Err(containment(format!(
                "controller {missing} not delegated to {}",
                root.display()
            )));
        }
        let leaf = root.join(LEAF);
        let runs = root.join(RUNS);
        let me = rustix::process::getpid().as_raw_nonzero().get();
        require_exclusive(&root, &runs, me)?;
        mkdir_once(&leaf)?;
        enable_controllers(&root, Some((&leaf, me)))?;
        mkdir_once(&runs)?;
        enable_controllers(&runs, None)?;
        Ok(Self { root, runs })
    }
}

#[cfg(not(target_os = "linux"))]
impl CgroupRoot {
    pub fn ensure() -> Result<&'static CgroupRoot, DaemonError> {
        Err(Self::unsupported())
    }

    pub fn get() -> Result<&'static CgroupRoot, DaemonError> {
        Err(Self::unsupported())
    }

    fn unsupported() -> DaemonError {
        DaemonError::Unsupported("mesh lane cgroup v2 delegation requires Linux".into())
    }
}

#[cfg(target_os = "linux")]
fn own_cgroup() -> Result<PathBuf, DaemonError> {
    let text = std::fs::read_to_string("/proc/self/cgroup")?;
    let relative = text
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| containment("no cgroup v2 membership in /proc/self/cgroup"))?;
    Ok(Path::new(CGROUP_FS).join(relative.trim_start_matches('/')))
}

#[cfg(target_os = "linux")]
fn mkdir_once(path: &Path) -> Result<(), DaemonError> {
    match std::fs::create_dir(path) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error.into()),
        _ => Ok(()),
    }
}

#[cfg(target_os = "linux")]
fn controllers_enabled(cgroup: &Path) -> Result<bool, DaemonError> {
    let enabled = std::fs::read_to_string(cgroup.join("cgroup.subtree_control"))?;
    Ok(CONTROLLERS
        .iter()
        .all(|c| enabled.split_whitespace().any(|e| e == *c)))
}

#[cfg(target_os = "linux")]
fn cgroup_pids(cgroup: &Path) -> Result<Vec<i32>, DaemonError> {
    std::fs::read_to_string(cgroup.join("cgroup.procs"))?
        .lines()
        .map(|pid| {
            pid.parse()
                .map_err(|_| containment(format!("bad pid {pid:?} in {}", cgroup.display())))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn not_exclusive(pid: i32, cgroup: &Path) -> DaemonError {
    containment(format!(
        "pid {pid} in {} is not akortd: delegation must be exclusive",
        cgroup.display()
    ))
}

/// Every pid in the delegated subtree outside the daemon's own runs must be the daemon itself.
#[cfg(target_os = "linux")]
fn require_exclusive(cgroup: &Path, runs: &Path, me: i32) -> Result<(), DaemonError> {
    if let Some(foreign) = cgroup_pids(cgroup)?.into_iter().find(|pid| *pid != me) {
        return Err(not_exclusive(foreign, cgroup));
    }
    for entry in std::fs::read_dir(cgroup)? {
        let path = entry?.path();
        if path.is_dir() && path != runs {
            require_exclusive(&path, runs, me)?;
        }
    }
    Ok(())
}

/// No-internal-processes rule: the daemon moves itself out first; any other pid aborts (never migrated).
#[cfg(target_os = "linux")]
fn enable_controllers(cgroup: &Path, evacuate_to: Option<(&Path, i32)>) -> Result<(), DaemonError> {
    let wanted = CONTROLLERS.map(|c| format!("+{c}")).join(" ");
    let mut last_error = None;
    for _ in 0..16 {
        if controllers_enabled(cgroup)? {
            return Ok(());
        }
        if let Some((leaf, me)) = evacuate_to {
            for pid in cgroup_pids(cgroup)? {
                if pid != me {
                    return Err(not_exclusive(pid, cgroup));
                }
                std::fs::write(leaf.join("cgroup.procs"), pid.to_string())?;
            }
        }
        match std::fs::write(cgroup.join("cgroup.subtree_control"), &wanted) {
            Ok(()) => return Ok(()),
            Err(error) if error.raw_os_error() == Some(rustix::io::Errno::BUSY.raw_os_error()) => {
                last_error = Some(error);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(containment(format!(
        "could not enable {wanted} in {}: {}",
        cgroup.display(),
        last_error.map(|e| e.to_string()).unwrap_or_default()
    )))
}

/// One run's cgroup under `akortd-runs`; only `populated 0` or a new `boot_id` proves its processes exited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunCgroup {
    path: PathBuf,
}

impl RunCgroup {
    /// Accepts only `run-*` directly under the delegated `akortd-runs`, so a ledger row can't aim elsewhere.
    pub fn at(path: &Path) -> Result<Self, DaemonError> {
        Self::within(&CgroupRoot::get()?.runs, path)
    }

    /// Checks the path alone, before anything is read from or written to it.
    fn within(runs: &Path, path: &Path) -> Result<Self, DaemonError> {
        let valid_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("run-"))
            .is_some_and(valid_run_id);
        if path.parent() != Some(runs) || !valid_name {
            return Err(containment(format!(
                "{} is not a run cgroup",
                path.display()
            )));
        }
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    fn create(path: &Path, limits: &RunLimits) -> Result<Self, DaemonError> {
        let cgroup = Self::at(path)?;
        std::fs::create_dir(&cgroup.path)?;
        let applied = cgroup.apply(limits);
        if applied.is_err() {
            let _ = cgroup.remove();
        }
        applied.map(|()| cgroup)
    }

    fn apply(&self, limits: &RunLimits) -> Result<(), DaemonError> {
        std::fs::write(self.file("memory.max"), limits.memory_bytes.to_string())?;
        match std::fs::write(self.file("memory.swap.max"), "0") {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        // A run that hits memory.max dies whole, never one process of it.
        std::fs::write(self.file("memory.oom.group"), "1")?;
        std::fs::write(self.file("pids.max"), limits.pids.to_string())?;
        let quota = u64::from(limits.cpu_millicores.max(1)) * 100;
        std::fs::write(self.file("cpu.max"), format!("{quota} 100000"))?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    pub fn exists(&self) -> bool {
        self.path.is_dir()
    }

    pub fn contains(&self, pid: i32) -> Result<bool, DaemonError> {
        let pid = pid.to_string();
        Ok(std::fs::read_to_string(self.file("cgroup.procs"))?
            .lines()
            .any(|line| line == pid))
    }

    pub fn populated(&self) -> Result<bool, DaemonError> {
        let events = std::fs::read_to_string(self.file("cgroup.events"))?;
        Ok(events.lines().any(|line| line == "populated 1"))
    }

    /// Resolves on `populated 0`, woken by inotify on `cgroup.events` (never polled).
    pub async fn exited(&self) -> Result<(), DaemonError> {
        sys::until_modified(&self.file("cgroup.events"), || {
            self.populated().map(|populated| !populated)
        })
        .await
    }

    pub fn kill(&self) -> Result<(), DaemonError> {
        Ok(std::fs::write(self.file("cgroup.kill"), "1")?)
    }

    pub fn remove(&self) -> Result<(), DaemonError> {
        match std::fs::remove_dir(&self.path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => {
                live_runs().remove(&self.path);
                Ok(())
            }
        }
    }
}

/// Run cgroups held by an in-flight launch or live [`Launched`]; released ones become reapable in-process.
fn live_runs() -> std::sync::MutexGuard<'static, std::collections::HashSet<PathBuf>> {
    static LIVE: OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> = OnceLock::new();
    LIVE.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Removes its run cgroup from [`live_runs`] when the launch or live process lets go of it.
#[derive(Debug)]
struct LiveRun {
    path: PathBuf,
}

impl LiveRun {
    fn new(path: PathBuf) -> Self {
        live_runs().insert(path.clone());
        Self { path }
    }
}

impl Drop for LiveRun {
    fn drop(&mut self) {
        live_runs().remove(&self.path);
    }
}

fn valid_run_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `/proc/<pid>/stat` starttime (field 22), so a reused pid never matches a recorded identity.
pub fn start_identity(pid: i32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, after_comm) = stat.rsplit_once(')')?;
        after_comm.split_whitespace().nth(19).map(str::to_owned)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// Spawns the shim with the prefix it is handed; runs on the dedicated launcher thread.
pub type ShimSpawn =
    Box<dyn FnOnce(Vec<OsString>) -> Result<PendingLaunch, ContainmentError> + Send>;

/// The bwrap launch of `program` behind the shim prefix; its readiness can only follow the gate byte.
pub fn contained(
    policy: ContainmentPolicy,
    spec: WorkerSandboxSpec,
    program: OsString,
    args: Vec<OsString>,
    io: SpawnIo,
) -> ShimSpawn {
    Box::new(move |prefix| {
        let spec = spec.with_launcher_prefix(prefix);
        spawn_contained(&policy, &spec, &program, &args[..], io)
    })
}

type Job = Box<dyn FnOnce() + Send>;

/// bwrap's `--die-with-parent` fires when the spawning *thread* exits, so every shim spawns on one thread that never does.
fn launcher_thread() -> Result<&'static mpsc::Sender<Job>, DaemonError> {
    static THREAD: OnceLock<Result<mpsc::Sender<Job>, String>> = OnceLock::new();
    THREAD
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Job>();
            std::thread::Builder::new()
                .name("akortd-lane-launcher".into())
                .spawn(move || rx.into_iter().for_each(|job| job()))
                .map(|_| tx)
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(containment)
}

async fn spawn_on_launcher_thread(
    spawn: ShimSpawn,
    prefix: Vec<OsString>,
) -> Result<PendingLaunch, DaemonError> {
    let handle = tokio::runtime::Handle::current();
    let (tx, rx) = tokio::sync::oneshot::channel();
    launcher_thread()?
        .send(Box::new(move || {
            let _runtime = handle.enter();
            let _ = tx.send(spawn(prefix));
        }))
        .map_err(|_| containment("lane launcher thread stopped"))?;
    rx.await
        .map_err(|_| containment("lane launcher thread dropped the spawn"))?
        .map_err(containment)
}

/// A gated-and-released run: `child` is the shim, now exec'd into the launched program.
#[derive(Debug)]
pub struct Launched {
    pub identity: ProcIdentity,
    pub cgroup: RunCgroup,
    pub child: Child,
    /// The shim's pidfd, opened at spawn; the only handle `terminate` signals through.
    pub pidfd: PidHandle,
    _live: LiveRun,
}

/// The shim end of the gate socket, as far as the byte write needs it.
trait GateStream {
    fn try_write(&self, buf: &[u8]) -> std::io::Result<usize>;
    fn writable(&self) -> impl std::future::Future<Output = std::io::Result<()>>;
}

/// B0 steps 3-4: the decisive lease check, then a non-blocking write; `WouldBlock` waits (bounded) and rechecks.
async fn write_gate_byte(
    clock: &dyn BootClock,
    permit: &GatePermit,
    stream: &impl GateStream,
) -> Result<(), DaemonError> {
    loop {
        if permit
            .lease_until_ms
            .is_some_and(|lease| clock.now_ms() >= lease)
        {
            return Err(containment("the lane lease expired before its gate byte"));
        }
        match stream.try_write(b"G") {
            Ok(1) => {
                permit.written.store(true, Ordering::SeqCst);
                return Ok(());
            }
            Ok(_) => return Err(containment("lane shim closed its gate")),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::select! {
                    ready = stream.writable() => ready?,
                    _ = clock.boottime_deadline(GATE_WRITE_DEADLINE) => {
                        return Err(containment("lane gate byte write timed out"));
                    }
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Persists `next` first and adopts it in memory only once the ledger holds it.
async fn commit(
    ledger: &dyn ProcLedger,
    identity: &mut ProcIdentity,
    next: ProcIdentity,
) -> Result<(), DaemonError> {
    ledger.record(&next).await?;
    *identity = next;
    Ok(())
}

/// Only a change between two readable boot ids proves a reboot; a blank one proves nothing.
fn rebooted(recorded: &str, current: &str) -> bool {
    let (recorded, current) = (recorded.trim(), current.trim());
    !recorded.is_empty() && !current.is_empty() && recorded != current
}

#[derive(Clone)]
pub struct LaneLauncher {
    runtime: MeshRuntime,
    shim: Vec<OsString>,
}

#[cfg(feature = "mesh-test-hooks")]
static TEST_SHIM: OnceLock<Vec<OsString>> = OnceLock::new();

/// Gate binaries are libtest executables, not `akortd`: every launcher the daemon builds for itself
/// (including the real RPC handlers') must exec this shim argv instead. Set once, before any launch.
#[cfg(feature = "mesh-test-hooks")]
pub fn set_test_shim(argv: Vec<OsString>) {
    let _ = TEST_SHIM.set(argv);
}

impl LaneLauncher {
    /// Uses this executable as the shim; a binary that is not `akortd` must set `with_shim`.
    pub fn new(runtime: &MeshRuntime) -> Result<Self, DaemonError> {
        #[cfg(feature = "mesh-test-hooks")]
        if let Some(shim) = TEST_SHIM.get() {
            return Ok(Self {
                runtime: runtime.clone(),
                shim: shim.clone(),
            });
        }
        let exe = std::env::current_exe()?;
        Ok(Self {
            runtime: runtime.clone(),
            shim: vec![exe.into(), SHIM_ARG.into()],
        })
    }

    /// Argv that reaches `shim_main` with the shim arguments appended, e.g. `[CARGO_BIN_EXE_akortd, "__lane-shim"]`.
    pub fn with_shim(mut self, argv: Vec<OsString>) -> Self {
        self.shim = argv;
        self
    }

    fn clock(&self) -> &dyn BootClock {
        self.runtime.clock().as_ref()
    }

    /// S7 steps 1-4: `spawning`, cgroup, shim ack, `gated`, `running` under its [`GatePermit`], gate byte, bwrap ready.
    pub async fn launch(
        &self,
        ledger: &dyn ProcLedger,
        run_id: &str,
        limits: &RunLimits,
        spawn: ShimSpawn,
    ) -> Result<Launched, DaemonError> {
        if !valid_run_id(run_id) {
            return Err(containment(format!("invalid run id {run_id:?}")));
        }
        let root = CgroupRoot::get()?;
        let mut identity = ProcIdentity {
            cgroup_path: root.runs.join(format!("run-{run_id}")),
            shim_pid: None,
            start_identity: None,
            boot_id: self.clock().boot_id(),
            state: ProcState::Spawning,
            exited_at_ms: None,
        };
        ledger.record(&identity).await?;
        let live = LiveRun::new(identity.cgroup_path.clone());
        let cgroup = RunCgroup::create(&identity.cgroup_path, limits)?;

        let gate = format!("akortd-gate-{:032x}", rand::random::<u128>());
        let listener = match sys::bind_gate_async(&gate) {
            Ok(listener) => listener,
            Err(error) => {
                return Err(self
                    .abort(ledger, &mut identity, &cgroup, None, error.into())
                    .await);
            }
        };
        let hold = self.hold_before_join().await;
        let mut prefix = self.shim.clone();
        prefix.extend([
            cgroup.path().as_os_str().to_owned(),
            gate.into(),
            limits
                .fsize_bytes
                .map_or("-".into(), |v| v.to_string())
                .into(),
            limits.nofile.map_or("-".into(), |v| v.to_string()).into(),
            if hold { HOLD_FLAG } else { "-" }.into(),
            "--".into(),
        ]);
        let pending = match spawn_on_launcher_thread(spawn, prefix).await {
            Ok(pending) => pending,
            Err(error) => {
                return Err(self
                    .abort(ledger, &mut identity, &cgroup, None, error)
                    .await);
            }
        };

        // Opened while the shim is our unreaped child, so the pidfd can never name a reused pid.
        let shim = pending
            .child()
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .ok_or_else(|| containment("lane shim exited before its ready ack"))
            .and_then(|pid| Ok((pid, sys::pidfd(pid)?)));
        let (pid, pidfd) = match shim {
            Ok(shim) => shim,
            Err(error) => {
                return Err(self
                    .abort(
                        ledger,
                        &mut identity,
                        &cgroup,
                        Some(pending.into_child()),
                        error,
                    )
                    .await);
            }
        };
        let ready = self
            .await_ready(&listener, pid, &pidfd, pending.mode(), hold)
            .await;
        let stream = match ready {
            Ok(stream) => stream,
            Err(error) if hold => return Err(error),
            Err(error) => {
                return Err(self
                    .abort(
                        ledger,
                        &mut identity,
                        &cgroup,
                        Some(pending.into_child()),
                        error,
                    )
                    .await);
            }
        };
        #[cfg(target_os = "linux")]
        drop(listener);

        let joined = cgroup.contains(pid);
        if !matches!(joined, Ok(true)) {
            let error = joined
                .err()
                .unwrap_or_else(|| containment("shim not in its run cgroup"));
            return Err(self
                .abort(
                    ledger,
                    &mut identity,
                    &cgroup,
                    Some(pending.into_child()),
                    error,
                )
                .await);
        }
        let gated = ProcIdentity {
            shim_pid: Some(pid),
            start_identity: start_identity(pid),
            state: ProcState::Gated,
            ..identity.clone()
        };
        if let Err(error) = commit(ledger, &mut identity, gated).await {
            return Err(self
                .abort(
                    ledger,
                    &mut identity,
                    &cgroup,
                    Some(pending.into_child()),
                    error,
                )
                .await);
        }
        let running = ProcIdentity {
            state: ProcState::Running,
            ..identity.clone()
        };
        let permit = match ledger.release_gate(&running).await {
            Ok(permit) => permit,
            Err(error) => {
                return Err(self
                    .abort(
                        ledger,
                        &mut identity,
                        &cgroup,
                        Some(pending.into_child()),
                        error,
                    )
                    .await);
            }
        };
        identity = running;
        // The last await before the byte; a crash here drops the gate stream, so the shim reads EOF and never execs.
        #[cfg(any(test, feature = "mesh-test-hooks"))]
        self.runtime
            .failpoints()
            .hit(Point::LaneProcessAfterSpawnBeforeGate)
            .await?;

        let released = write_gate_byte(self.clock(), &permit, &stream).await;
        #[cfg(target_os = "linux")]
        drop(stream);
        drop(permit);
        if let Err(error) = released {
            return Err(self
                .abort(
                    ledger,
                    &mut identity,
                    &cgroup,
                    Some(pending.into_child()),
                    error,
                )
                .await);
        }
        // Only a released launch execs the program, so a failed or cancelled wait provably ran nothing.
        let child = match pending.ready_async().await.map_err(containment) {
            Ok(ContainedChild { child, .. }) => child,
            Err(error) => {
                return Err(self
                    .abort(ledger, &mut identity, &cgroup, None, error)
                    .await);
            }
        };
        Ok(Launched {
            identity,
            cgroup,
            child,
            pidfd,
            _live: live,
        })
    }

    async fn await_ready(
        &self,
        listener: &GateListener,
        pid: i32,
        pidfd: &PidHandle,
        mode: ContainmentMode,
        hold: bool,
    ) -> Result<GateConn, DaemonError> {
        if mode != ContainmentMode::Contained {
            return Err(containment("refusing an uncontained lane launch"));
        }
        // Not `child.wait()`: tokio closes the child's stdin when `wait` is first polled, even if cancelled.
        let shim_exit = sys::exited(sys::clone_pidfd(pidfd)?)?;
        let handshake = sys::accept_gate(listener, pid);
        let (stream, ack) = tokio::select! {
            result = handshake => result?,
            _ = shim_exit => return Err(containment("lane shim exited before its ready ack")),
            _ = self.clock().boottime_deadline(READY_TIMEOUT) => {
                return Err(containment("lane shim ready ack timed out"));
            }
        };
        match ack {
            b'R' if !hold => Ok(stream),
            #[cfg(any(test, feature = "mesh-test-hooks"))]
            b'H' if hold => Err(super::failpoint::crashed(Point::LaneProcessShimBeforeJoin)),
            other => Err(containment(format!("unexpected lane shim ack {other:#x}"))),
        }
    }

    #[cfg(any(test, feature = "mesh-test-hooks"))]
    async fn hold_before_join(&self) -> bool {
        self.runtime
            .failpoints()
            .hit(Point::LaneProcessShimBeforeJoin)
            .await
            .is_err()
    }

    #[cfg(not(any(test, feature = "mesh-test-hooks")))]
    async fn hold_before_join(&self) -> bool {
        false
    }

    /// The gate never opened, so nothing exec'd: reap the shim, then prove the cgroup empty.
    async fn abort(
        &self,
        ledger: &dyn ProcLedger,
        identity: &mut ProcIdentity,
        cgroup: &RunCgroup,
        child: Option<Child>,
        cause: DaemonError,
    ) -> DaemonError {
        if let Some(mut child) = child {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        let _ = cgroup.kill();
        if let Err(error) = self.finish(ledger, identity).await {
            tracing::warn!(cgroup = %cgroup.path().display(), %error, "lane launch cleanup left its cgroup for boot recovery");
        }
        cause
    }

    /// SIGTERM through the spawn-time pidfd (never a recorded raw pid), then `cgroup.kill` after 5 s of BOOTTIME.
    pub async fn terminate(
        &self,
        identity: &ProcIdentity,
        pidfd: Option<&PidHandle>,
    ) -> Result<(), DaemonError> {
        let cgroup = RunCgroup::at(&identity.cgroup_path)?;
        if rebooted(&identity.boot_id, &self.clock().boot_id()) || !cgroup.populated()? {
            return Ok(());
        }
        if let Some(pidfd) = pidfd {
            let _ = sys::terminate(pidfd);
        }
        tokio::select! {
            result = cgroup.exited() => return result,
            _ = self.clock().boottime_deadline(TERM_GRACE) => {}
        }
        cgroup.kill()?;
        cgroup.exited().await
    }

    /// Waits for the exit proof, records `exited_at`, and only then removes the cgroup.
    pub async fn finish(
        &self,
        ledger: &dyn ProcLedger,
        identity: &mut ProcIdentity,
    ) -> Result<(), DaemonError> {
        let cgroup = RunCgroup::at(&identity.cgroup_path)?;
        if identity.exited_at_ms.is_none() {
            let rebooted = rebooted(&identity.boot_id, &self.clock().boot_id());
            // A `spawning` row whose cgroup was never made had no cgroup to join, so nothing ran.
            let never_created = identity.state == ProcState::Spawning && !cgroup.exists();
            if !rebooted && !never_created {
                #[cfg(any(test, feature = "mesh-test-hooks"))]
                self.runtime
                    .failpoints()
                    .hit(Point::LaneProcessBeforeExitWait)
                    .await?;
                cgroup.exited().await?;
            }
            let exited = ProcIdentity {
                state: ProcState::Exited,
                exited_at_ms: Some(self.clock().now_ms()),
                ..identity.clone()
            };
            commit(ledger, identity, exited).await?;
            #[cfg(any(test, feature = "mesh-test-hooks"))]
            self.runtime
                .failpoints()
                .hit(Point::LaneProcessAfterExitCommit)
                .await?;
        }
        cgroup.remove()
    }

    /// Boot reconcile for any unexited row; `kill` stops a survivor first, otherwise this waits for it.
    pub async fn recover(
        &self,
        ledger: &dyn ProcLedger,
        identity: &mut ProcIdentity,
        kill: bool,
    ) -> Result<(), DaemonError> {
        let cgroup = RunCgroup::at(&identity.cgroup_path)?;
        let same_boot = !rebooted(&identity.boot_id, &self.clock().boot_id());
        if identity.exited_at_ms.is_none() && same_boot && !cgroup.exists() {
            if identity.state != ProcState::Spawning {
                return Err(containment(format!(
                    "exit unproven: {} is gone without a recorded exit",
                    cgroup.path().display()
                )));
            }
        } else if identity.exited_at_ms.is_none() && same_boot && kill {
            cgroup.kill()?;
        }
        self.finish(ledger, identity).await
    }

    /// Kills every git run spawned under `prefix` ([`git_run_id`]), proves each empty, then removes it.
    pub async fn reap_prefix(&self, prefix: &str) -> Result<usize, DaemonError> {
        if !valid_run_id(prefix) {
            return Err(containment(format!("invalid run prefix {prefix:?}")));
        }
        let wanted = format!("run-{}", git_run_prefix(prefix));
        reap_runs(|_, name| name.starts_with(&wanted)).await
    }

    /// Boot only: reaps each git run of an earlier instance that no ledger row names in any state.
    pub async fn reap_orphan_git_runs(
        ledgered: &std::collections::HashSet<PathBuf>,
    ) -> Result<usize, DaemonError> {
        reap_runs(|path, name| {
            is_git_run(name) && !ledgered.contains(path) && !live_runs().contains(path)
        })
        .await
    }

    /// Boot only: each populated run of an earlier instance that no ledger row names in any state, left untouched.
    /// Git runs are excluded: [`Self::reap_orphan_git_runs`] reaps those.
    pub fn unowned_populated_runs(
        ledgered: &std::collections::HashSet<PathBuf>,
    ) -> Result<Vec<PathBuf>, DaemonError> {
        Self::unowned_populated_runs_in(&CgroupRoot::get()?.runs, ledgered)
    }

    fn unowned_populated_runs_in(
        runs: &Path,
        ledgered: &std::collections::HashSet<PathBuf>,
    ) -> Result<Vec<PathBuf>, DaemonError> {
        let mut unowned = Vec::new();
        for entry in std::fs::read_dir(runs)? {
            let path = entry?.path();
            let lane_run = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("run-") && !is_git_run(name));
            if !lane_run || ledgered.contains(&path) || live_runs().contains(&path) {
                continue;
            }
            let cgroup = RunCgroup { path };
            match cgroup.populated() {
                Ok(true) => unowned.push(cgroup.path),
                Ok(false) => {}
                Err(_) if !cgroup.exists() => {}
                Err(error) => return Err(error),
            }
        }
        unowned.sort();
        Ok(unowned)
    }
}

/// Kills each run cgroup `select` picks by path and name, proves it empty, then removes it.
async fn reap_runs(select: impl Fn(&Path, &str) -> bool) -> Result<usize, DaemonError> {
    let mut reaped = 0;
    for entry in std::fs::read_dir(&CgroupRoot::get()?.runs)? {
        let path = entry?.path();
        let matches = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| select(&path, name));
        if !matches {
            continue;
        }
        let cgroup = RunCgroup::at(&path)?;
        match cgroup.kill() {
            Err(DaemonError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            killed => killed?,
        }
        cgroup.exited().await?;
        cgroup.remove()?;
        reaped += 1;
    }
    Ok(reaped)
}

fn is_git_run(name: &str) -> bool {
    name.starts_with("run-git-")
}

fn git_run_prefix(prefix: &str) -> String {
    format!("git-{prefix}-")
}

/// A contained git run's id: `git-<uuid>`, or `git-<prefix>-<uuid>`, which [`LaneLauncher::reap_prefix`] matches.
#[doc(hidden)]
pub fn git_run_id(prefix: Option<&str>) -> String {
    let id = uuid::Uuid::now_v7().simple();
    match prefix {
        Some(prefix) => format!("{}{id}", git_run_prefix(prefix)),
        None => format!("git-{id}"),
    }
}

/// `akortd __lane-shim …`: join the cgroup, apply rlimits, ack, and exec only on the gate byte.
pub fn shim_main(args: impl Iterator<Item = String>) -> ExitCode {
    ExitCode::from(shim_run(args, None))
}

fn shim_run(args: impl Iterator<Item = String>, stdout: Option<std::fs::File>) -> u8 {
    match shim(args, stdout) {
        Ok(never) => match never {},
        Err(error) => {
            eprintln!("akortd {SHIM_ARG}: {error}");
            EXIT_NO_EXEC
        }
    }
}

#[cfg(target_os = "linux")]
fn shim(
    mut args: impl Iterator<Item = String>,
    stdout: Option<std::fs::File>,
) -> Result<std::convert::Infallible, String> {
    let mut next = |what: &str| args.next().ok_or_else(|| format!("missing {what}"));
    let cgroup = PathBuf::from(next("cgroup")?);
    let gate = next("gate")?;
    let fsize = next("fsize")?;
    let nofile = next("nofile")?;
    let flag = next("flag")?;
    if next("--")? != "--" {
        return Err("expected -- before argv".into());
    }
    let argv: Vec<String> = args.collect();
    let (program, rest) = argv.split_first().ok_or("empty argv")?;
    let mut stream = sys::connect_gate(&gate).map_err(|e| format!("gate connect: {e}"))?;

    if flag == HOLD_FLAG {
        hold_before_join(&mut stream)?;
    } else if flag != "-" {
        return Err(format!("unknown flag {flag:?}"));
    }
    let pid = rustix::process::getpid().as_raw_nonzero().to_string();
    std::fs::write(cgroup.join("cgroup.procs"), pid).map_err(|e| format!("cgroup join: {e}"))?;
    set_rlimit(rustix::process::Resource::Fsize, &fsize)?;
    set_rlimit(rustix::process::Resource::Nofile, &nofile)?;
    stream
        .write_all(b"R")
        .map_err(|e| format!("ready ack: {e}"))?;

    let mut gate_byte = [0u8; 1];
    match stream.read(&mut gate_byte) {
        Ok(1) if gate_byte[0] == b'G' => {}
        _ => return Err("gate closed before release; not executing".into()),
    }
    // The gate socket is CLOEXEC, so the launched program never inherits it.
    let mut command = std::process::Command::new(program);
    command.args(rest);
    if let Some(stdout) = stdout {
        command.stdout(stdout);
    }
    let error = std::os::unix::process::CommandExt::exec(&mut command);
    Err(format!("exec {program}: {error}"))
}

#[cfg(not(target_os = "linux"))]
fn shim(
    mut args: impl Iterator<Item = String>,
    stdout: Option<std::fs::File>,
) -> Result<std::convert::Infallible, String> {
    let _ = (
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        args.next(),
        stdout,
    );
    Err("unsupported: mesh lane shim requires Linux".into())
}

#[cfg(all(target_os = "linux", any(test, feature = "mesh-test-hooks")))]
fn hold_before_join(stream: &mut std::os::unix::net::UnixStream) -> Result<(), String> {
    stream.write_all(b"H").map_err(|e| e.to_string())?;
    let _ = stream.read(&mut [0u8; 1]);
    Err("held before cgroup join; gate closed".into())
}

#[cfg(all(target_os = "linux", not(any(test, feature = "mesh-test-hooks"))))]
fn hold_before_join(_stream: &mut std::os::unix::net::UnixStream) -> Result<(), String> {
    Err("hold flag requires mesh-test-hooks".into())
}

#[cfg(target_os = "linux")]
fn set_rlimit(resource: rustix::process::Resource, value: &str) -> Result<(), String> {
    if value == "-" {
        return Ok(());
    }
    let limit = value
        .parse::<u64>()
        .map_err(|e| format!("rlimit {value:?}: {e}"))?;
    rustix::process::setrlimit(
        resource,
        rustix::process::Rlimit {
            current: Some(limit),
            maximum: Some(limit),
        },
    )
    .map_err(|e| format!("setrlimit: {e}"))
}

#[cfg(target_os = "linux")]
mod sys {
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::OwnedFd;
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
    use std::path::Path;

    use rustix::fs::inotify;
    use tokio::io::unix::AsyncFd;
    use tokio::io::{AsyncReadExt, Interest};

    use crate::error::DaemonError;

    pub(super) type GateListener = tokio::net::UnixListener;
    pub(super) type GateConn = tokio::net::UnixStream;

    impl super::GateStream for tokio::net::UnixStream {
        fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
            tokio::net::UnixStream::try_write(self, buf)
        }

        fn writable(&self) -> impl std::future::Future<Output = io::Result<()>> {
            tokio::net::UnixStream::writable(self)
        }
    }

    fn bind_gate(name: &str) -> io::Result<UnixListener> {
        let listener = UnixListener::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes())?)?;
        listener.set_nonblocking(true)?;
        Ok(listener)
    }

    pub(super) fn bind_gate_async(name: &str) -> io::Result<GateListener> {
        bind_gate(name).and_then(tokio::net::UnixListener::from_std)
    }

    pub(super) async fn accept_gate(
        listener: &GateListener,
        pid: i32,
    ) -> Result<(GateConn, u8), DaemonError> {
        loop {
            let (mut stream, _) = listener.accept().await?;
            if stream.peer_cred()?.pid() != Some(pid) {
                continue;
            }
            let ack = stream.read_u8().await?;
            return Ok((stream, ack));
        }
    }

    pub(super) fn clone_pidfd(fd: &super::PidHandle) -> io::Result<super::PidHandle> {
        fd.try_clone()
    }

    pub(super) fn connect_gate(name: &str) -> io::Result<UnixStream> {
        UnixStream::connect_addr(&SocketAddr::from_abstract_name(name.as_bytes())?)
    }

    /// Only race-free for an unreaped child: its pid cannot be reused until we reap it.
    pub(super) fn pidfd(pid: i32) -> Result<super::PidHandle, DaemonError> {
        let pid = rustix::process::Pid::from_raw(pid)
            .ok_or_else(|| DaemonError::Containment("invalid shim pid".into()))?;
        Ok(
            rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::NONBLOCK)
                .map_err(io::Error::from)?,
        )
    }

    pub(super) fn terminate(pidfd: &super::PidHandle) -> io::Result<()> {
        Ok(rustix::process::pidfd_send_signal(
            pidfd,
            rustix::process::Signal::TERM,
        )?)
    }

    /// Resolves when the pidfd's process exits (the fd turns readable); armed before returning.
    pub(super) fn exited(
        fd: OwnedFd,
    ) -> Result<impl std::future::Future<Output = ()> + use<>, DaemonError> {
        // The owned pidfd is moved in, so the I/O-safety deprecation does not apply; unsafe is forbidden.
        #[allow(deprecated)]
        let fd = AsyncFd::with_interest(fd, Interest::READABLE)?;
        Ok(async move {
            let _ = fd.readable().await;
        })
    }

    /// Checks `done` after arming the watch and again after each change event: no polling.
    pub(super) async fn until_modified(
        file: &Path,
        done: impl Fn() -> Result<bool, DaemonError>,
    ) -> Result<(), DaemonError> {
        let fd = inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)
            .map_err(io::Error::from)?;
        inotify::add_watch(&fd, file, inotify::WatchFlags::MODIFY).map_err(io::Error::from)?;
        // The owned inotify fd is moved in, so the I/O-safety deprecation does not apply; unsafe is forbidden.
        #[allow(deprecated)]
        let fd = AsyncFd::with_interest(fd, Interest::READABLE)?;
        loop {
            if done()? {
                return Ok(());
            }
            let mut ready = fd.readable().await?;
            let mut buf = [MaybeUninit::<u8>::uninit(); 1024];
            let drained: Result<io::Result<()>, _> = ready.try_io(|inner| {
                let mut reader = inotify::Reader::new(inner.get_ref(), &mut buf);
                loop {
                    reader.next().map_err(io::Error::from)?;
                }
            });
            if let Ok(Err(error)) = drained {
                return Err(error.into());
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    use std::io;
    use std::path::Path;

    use crate::error::DaemonError;

    pub(super) struct GateListener(());
    pub(super) struct GateConn(());

    impl super::GateStream for GateConn {
        fn try_write(&self, _buf: &[u8]) -> io::Result<usize> {
            Err(unsupported())
        }

        fn writable(&self) -> impl std::future::Future<Output = io::Result<()>> {
            std::future::ready(Err(unsupported()))
        }
    }

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "mesh lane containment requires Linux",
        )
    }

    fn unsupported_error() -> DaemonError {
        DaemonError::Unsupported("mesh lane containment requires Linux".into())
    }

    pub(super) fn bind_gate_async(_name: &str) -> io::Result<GateListener> {
        Err(unsupported())
    }

    pub(super) async fn accept_gate(
        _listener: &GateListener,
        _pid: i32,
    ) -> Result<(GateConn, u8), DaemonError> {
        Err(unsupported_error())
    }

    pub(super) fn clone_pidfd(_fd: &super::PidHandle) -> io::Result<super::PidHandle> {
        Err(unsupported())
    }

    pub(super) fn pidfd(_pid: i32) -> Result<super::PidHandle, DaemonError> {
        Err(unsupported_error())
    }

    pub(super) fn terminate(_pidfd: &super::PidHandle) -> io::Result<()> {
        Err(unsupported())
    }

    pub(super) fn exited(
        _fd: super::PidHandle,
    ) -> Result<impl std::future::Future<Output = ()> + use<>, DaemonError> {
        Err::<std::future::Pending<()>, _>(unsupported_error())
    }

    pub(super) async fn until_modified(
        _file: &Path,
        _done: impl Fn() -> Result<bool, DaemonError>,
    ) -> Result<(), DaemonError> {
        Err(unsupported_error())
    }
}

/// Parks stdout on a free fd (never one the launch inherits, e.g. bwrap's seccomp memfd) before libtest prints.
#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
const PARK_STDOUT: &str = r#"for fd in 9 8 7 6 5 4 3; do if [ ! -e /proc/self/fd/$fd ]; then eval "exec $fd>&1"; export AKORT_TEST_STDOUT_FD=$fd; break; fi; done; exec >/dev/null; exec "$@""#;

/// Re-enters the calling libtest binary as the shim; `entry` is the path of its test that runs [`test_shim_entry`].
#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
#[doc(hidden)]
pub fn test_launcher(runtime: &MeshRuntime, entry: &str) -> LaneLauncher {
    CgroupRoot::ensure().expect("delegated cgroup v2");
    let exe = std::env::current_exe().expect("test exe");
    LaneLauncher::new(runtime).expect("launcher").with_shim(
        [
            "/bin/sh".as_ref(),
            "-c".as_ref(),
            PARK_STDOUT.as_ref(),
            "sh".as_ref(),
            exe.as_os_str(),
            "--exact".as_ref(),
            entry.as_ref(),
            "--nocapture".as_ref(),
            "--test-threads=1".as_ref(),
            "--".as_ref(),
            SHIM_ARG.as_ref(),
        ]
        .map(OsString::from)
        .to_vec(),
    )
}

/// The body of a [`test_launcher`] entry test; returns at once when the argv carries no `__lane-shim`.
#[cfg(all(any(test, feature = "test-support"), target_os = "linux"))]
#[doc(hidden)]
pub fn test_shim_entry() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(at) = args.iter().position(|arg| arg == SHIM_ARG) {
        // `test_launcher`'s sh prefix parked the real stdout on a free fd so libtest's banner went to /dev/null.
        let fd = std::env::var("AKORT_TEST_STDOUT_FD").expect("parked stdout fd");
        let stdout = std::fs::OpenOptions::new()
            .write(true)
            .open(format!("/proc/self/fd/{fd}"))
            .expect("parked stdout");
        std::process::exit(shim_run(args.into_iter().skip(at + 1), Some(stdout)).into());
    }
}

/// Run with each test binary as the sole member of its own delegated scope (see `CgroupRoot::ensure`):
/// `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='systemd-run --user --scope --quiet -p Delegate=yes -p MemoryMax=4G -p MemorySwapMax=0 -p OOMPolicy=continue --'`.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::Stdio;
    use std::sync::Arc;

    use parking_lot::Mutex;
    use tokio::io::AsyncBufReadExt;

    use akort_daemon_kernel::ipc::SESSION_TOKEN_FILE;

    use super::*;
    use crate::containment::ensure_agent_socket_dir;
    use crate::mesh::clock::{FakeBootClock, SystemBootClock};

    /// libtest re-entry: the test binary serves as the shim when its argv carries `__lane-shim`.
    #[test]
    fn shim_entry() {
        test_shim_entry();
    }

    #[test]
    fn shim_entry_constant_names_the_entry_test() {
        let (_, module) = module_path!().split_once("::").expect("module path");
        assert_eq!(crate::SHIM_ENTRY, format!("{module}::shim_entry"));
    }

    /// How the test ledger's `release_gate` behaves: refuse, or lock a stand-in G3 and report a lease.
    #[derive(Default)]
    struct Gate {
        refuse: bool,
        lock: Option<Arc<tokio::sync::Mutex<()>>>,
        lease_until_ms: Option<i64>,
        written: Arc<AtomicBool>,
    }

    #[derive(Default)]
    struct Ledger(Mutex<Vec<ProcIdentity>>, Gate);

    impl ProcLedger for Ledger {
        fn record<'a>(&'a self, identity: &'a ProcIdentity) -> Io<'a, Result<(), DaemonError>> {
            self.0.lock().push(identity.clone());
            Box::pin(async { Ok(()) })
        }

        fn release_gate<'a>(
            &'a self,
            running: &'a ProcIdentity,
        ) -> Io<'a, Result<GatePermit, DaemonError>> {
            Box::pin(async move {
                if self.1.refuse {
                    return Err(containment("running record refused"));
                }
                let guard = match &self.1.lock {
                    Some(lock) => Some(lock.clone().lock_owned().await),
                    None => None,
                };
                self.record(running).await?;
                Ok(GatePermit {
                    guard,
                    lease_until_ms: self.1.lease_until_ms,
                    written: self.1.written.clone(),
                })
            })
        }
    }

    impl Ledger {
        fn states(&self) -> Vec<ProcState> {
            self.0.lock().iter().map(|row| row.state).collect()
        }

        fn last(&self) -> ProcIdentity {
            self.0.lock().last().cloned().expect("a recorded row")
        }
    }

    struct Fixture {
        root: PathBuf,
        worktree: PathBuf,
        sock_dir: PathBuf,
        launcher: LaneLauncher,
        runtime: MeshRuntime,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_clock(Arc::new(SystemBootClock))
        }

        fn with_clock(clock: Arc<dyn BootClock>) -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let root = PathBuf::from(format!("/tmp/akl-{}", &id[id.len() - 8..]));
            let state_dir = root.join("state");
            let worktree = root.join("worktree");
            std::fs::create_dir_all(&state_dir).expect("state dir");
            std::fs::create_dir_all(&worktree).expect("worktree");
            std::fs::write(state_dir.join(SESSION_TOKEN_FILE), "secret").expect("token");
            let sock_dir = ensure_agent_socket_dir(&state_dir, "lane-t").expect("sock dir");
            let runtime = MeshRuntime::new(clock);
            let launcher = test_launcher(&runtime, crate::SHIM_ENTRY);
            Self {
                root,
                worktree,
                sock_dir,
                launcher,
                runtime,
            }
        }

        fn bwrap_sh(&self, script: &str, io: SpawnIo) -> ShimSpawn {
            contained(
                ContainmentPolicy::new(),
                WorkerSandboxSpec::new("lane-t", &self.worktree, &self.sock_dir),
                "/bin/sh".into(),
                vec!["-c".into(), script.into()],
                io,
            )
        }

        fn marker(&self) -> PathBuf {
            self.worktree.join("ran")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// A zombie awaiting its reaper has already left the cgroup and counts as exited.
    fn running(pid: i32, start: &str) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next());
        state != Some("Z") && start_identity(pid).as_deref() == Some(start)
    }

    fn run_id() -> String {
        uuid::Uuid::now_v7().simple().to_string()
    }

    /// A plain directory standing in for the runs root; removed on drop.
    struct FakeRuns(PathBuf);

    impl FakeRuns {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("akort-runs-{}", run_id()));
            std::fs::create_dir(&root).expect("runs root");
            Self(root)
        }

        fn add(&self, name: &str, events: Option<&str>) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir(&path).expect("run");
            if let Some(events) = events {
                std::fs::write(path.join("cgroup.events"), events).expect("events");
            }
            path
        }
    }

    impl Drop for FakeRuns {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const POPULATED: Option<&str> = Some("populated 1\nfrozen 0\n");
    const EMPTY: Option<&str> = Some("populated 0\nfrozen 0\n");

    #[test]
    fn the_unowned_run_scan_picks_only_populated_lane_runs_without_a_row() {
        let runs = FakeRuns::new();
        let owned = runs.add("run-owned", POPULATED);
        let second = runs.add("run-cmd-b", POPULATED);
        let first = runs.add("run-cmd-a", POPULATED);
        runs.add("run-empty", EMPTY);
        runs.add("run-git-claim-1", POPULATED);
        runs.add("other", POPULATED);
        let ledgered = std::collections::HashSet::from([owned]);
        assert_eq!(
            LaneLauncher::unowned_populated_runs_in(&runs.0, &ledgered).expect("scan"),
            [first, second]
        );
    }

    #[test]
    fn the_unowned_run_scan_refuses_a_run_it_cannot_read() {
        let runs = FakeRuns::new();
        runs.add("run-unreadable", None);
        let none = std::collections::HashSet::new();
        assert!(LaneLauncher::unowned_populated_runs_in(&runs.0, &none).is_err());
        assert!(LaneLauncher::unowned_populated_runs_in(&runs.0.join("absent"), &none).is_err());
    }

    #[test]
    fn a_run_cgroup_is_accepted_only_directly_under_the_runs_root() {
        let runs = Path::new("/sys/fs/cgroup/unit/akortd-runs");
        assert!(RunCgroup::within(runs, &runs.join("run-cmd-c1")).is_ok());
        for refused in [
            "/sys/fs/cgroup/unit/run-cmd-c1",
            "/sys/fs/cgroup/unit/akortd-runs",
            "/sys/fs/cgroup/unit/akortd-runs/cmd-c1",
            "/sys/fs/cgroup/unit/akortd-runs/run-",
            "/sys/fs/cgroup/unit/akortd-runs/run-a/run-b",
            "/sys/fs/cgroup/unit/akortd-runs/run-../run-b",
            "/sys/fs/cgroup/other/akortd-runs/run-cmd-c1",
        ] {
            assert!(
                RunCgroup::within(runs, Path::new(refused)).is_err(),
                "{refused}"
            );
        }
    }

    const LIMITS: RunLimits = RunLimits {
        memory_bytes: 256 * 1024 * 1024,
        pids: 64,
        cpu_millicores: 1000,
        fsize_bytes: Some(64 * 1024 * 1024),
        nofile: Some(256),
    };

    #[test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    fn leaf_setup_is_idempotent_and_leaves_no_internal_processes() {
        let root = CgroupRoot::ensure().expect("delegated cgroup v2");
        assert_eq!(CgroupRoot::setup().expect("second setup"), *root);
        assert_eq!(own_cgroup().expect("own"), root.root.join(LEAF));
        assert!(controllers_enabled(&root.root).expect("root subtree"));
        assert!(controllers_enabled(&root.runs).expect("runs subtree"));
        let internal = std::fs::read_to_string(root.root.join("cgroup.procs")).expect("procs");
        assert!(
            internal.trim().is_empty(),
            "root still holds pids: {internal}"
        );
        assert!(RunCgroup::at(&root.root.join(LEAF)).is_err());
        assert!(RunCgroup::at(&root.runs.join("run-../x")).is_err());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn cancelling_the_readiness_wait_after_the_gate_never_execs_and_reaps_the_launch() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new();
        let ledger = Ledger::default();
        // A forwarder that never reports ready stalls the trampoline before `R`, after the gate byte.
        let started = fx.worktree.join("forwarder-started");
        std::fs::write(&started, "").expect("started");
        let bridge = fx.root.join("bridge");
        std::fs::write(
            &bridge,
            format!(
                "#!/bin/sh\necho up >> {}\nexec sleep 600\n",
                started.display()
            ),
        )
        .expect("bridge");
        std::fs::set_permissions(&bridge, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let egress = fx.sock_dir.join("egress.sock");
        let _egress = std::os::unix::net::UnixListener::bind(&egress).expect("bind egress");
        let spec = WorkerSandboxSpec::new("lane-t", &fx.worktree, &fx.sock_dir)
            .with_network_mode(crate::containment::NetworkMode::EgressProxy {
                egress_sock_path: egress,
            })
            .with_egress_forwarder(&bridge);
        let spawn = contained(
            ContainmentPolicy::new(),
            spec,
            "/bin/sh".into(),
            vec![
                "-c".into(),
                format!("touch {}", fx.marker().display()).into(),
            ],
            SpawnIo::default(),
        );
        let run = run_id();
        let launch = fx.launcher.launch(&ledger, &run, &LIMITS, spawn);
        let forwarder_up =
            sys::until_modified(&started, || Ok(std::fs::metadata(&started)?.len() > 0));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                result = launch => panic!("launch settled without readiness: {result:?}"),
                up = forwarder_up => up.expect("forwarder watch"),
            }
        })
        .await
        .expect("the sandbox never reached its forwarder");

        assert!(
            ledger.1.written.load(Ordering::SeqCst),
            "cancelled before the gate byte"
        );
        let gated = ledger.0.lock()[1].clone();
        let shim = gated.shim_pid.expect("shim pid");
        assert_ne!(
            start_identity(shim),
            gated.start_identity,
            "the cancelled launch's shim was left unreaped"
        );
        let cgroup = RunCgroup::at(&gated.cgroup_path).expect("run cgroup");
        tokio::time::timeout(std::time::Duration::from_secs(5), cgroup.exited())
            .await
            .expect("the cancelled launch left processes in its cgroup")
            .expect("exit proof");
        assert!(
            !fx.marker().exists(),
            "a cancelled launch executed its program"
        );
        let mut identity = ledger.last();
        fx.launcher
            .finish(&ledger, &mut identity)
            .await
            .expect("finish");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn the_boot_sweep_never_reaps_a_git_run_this_process_still_owns() {
        let fx = Fixture::new();
        let ledger = Ledger::default();
        let mut launched = fx
            .launcher
            .launch(
                &ledger,
                &git_run_id(None),
                &LIMITS,
                fx.bwrap_sh("exec cat", SpawnIo::piped()),
            )
            .await
            .expect("launch");
        // Not yet in any ledger snapshot, as a run admitted while an in-process boot sweeps.
        LaneLauncher::reap_orphan_git_runs(&std::collections::HashSet::new())
            .await
            .expect("sweep");
        assert!(
            launched.cgroup.exists(),
            "the sweep reaped a live run of this process"
        );
        drop(launched.child.stdin.take());
        let status = launched.child.wait().await.expect("wait");
        assert!(status.success(), "the live run was killed: {status:?}");
        fx.launcher
            .finish(&ledger, &mut launched.identity)
            .await
            .expect("exit proof");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn bwrap_run_executes_only_after_gate_inside_its_cgroup_and_proves_exit() {
        let fx = Fixture::new();
        let ledger = Ledger::default();
        let script = format!("cat /proc/self/cgroup > {}", fx.marker().display());
        let mut launched = fx
            .launcher
            .launch(
                &ledger,
                &run_id(),
                &LIMITS,
                fx.bwrap_sh(&script, SpawnIo::default()),
            )
            .await
            .expect("launch");
        assert!(launched.child.wait().await.expect("wait").success());
        fx.launcher
            .finish(&ledger, &mut launched.identity)
            .await
            .expect("exit proof");
        assert_eq!(
            ledger.states(),
            [
                ProcState::Spawning,
                ProcState::Gated,
                ProcState::Running,
                ProcState::Exited
            ]
        );
        let gated = &ledger.0.lock()[1];
        assert!(gated.shim_pid.is_some() && gated.start_identity.is_some());
        let seen = std::fs::read_to_string(fx.marker()).expect("command ran");
        let relative = launched
            .cgroup
            .path()
            .strip_prefix(CGROUP_FS)
            .expect("under cgroupfs");
        assert!(seen.contains(relative.to_str().expect("utf8")), "{seen}");
        assert!(!launched.cgroup.exists());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn crash_between_gated_commit_and_gate_never_execs() {
        let fx = Fixture::new();
        let ledger = Ledger::default();
        fx.runtime
            .failpoints()
            .crash(Point::LaneProcessAfterSpawnBeforeGate);
        let script = format!("touch {}", fx.marker().display());
        let error = fx
            .launcher
            .launch(
                &ledger,
                &run_id(),
                &LIMITS,
                fx.bwrap_sh(&script, SpawnIo::default()),
            )
            .await
            .expect_err("crash");
        assert!(
            error.to_string().contains("after_spawn_before_gate"),
            "{error}"
        );
        let mut row = ledger.last();
        assert_eq!(
            row.state,
            ProcState::Running,
            "running commits before the byte"
        );

        let reopened =
            LaneLauncher::new(&MeshRuntime::new(Arc::new(SystemBootClock))).expect("reopen");
        reopened
            .recover(&ledger, &mut row, false)
            .await
            .expect("recover");
        assert_eq!(ledger.last().state, ProcState::Exited);
        assert!(!row.cgroup_path.exists());
        assert!(!fx.marker().exists(), "command ran without its gate byte");
    }

    /// The launch failed at or before the gate: no byte, nothing ran, and the exit was proven and recorded.
    fn assert_never_gated(fx: &Fixture, ledger: &Ledger) {
        assert!(
            !ledger.1.written.load(Ordering::SeqCst),
            "gate byte written"
        );
        assert!(!fx.marker().exists(), "command ran without its gate byte");
        let last = ledger.last();
        assert_eq!(last.state, ProcState::Exited);
        assert!(last.exited_at_ms.is_some());
        assert!(
            !last.cgroup_path.exists(),
            "cgroup removed only after populated 0"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn gate_byte_is_never_written_when_release_gate_fails() {
        let fx = Fixture::new();
        let ledger = Ledger(
            Mutex::default(),
            Gate {
                refuse: true,
                ..Gate::default()
            },
        );
        let script = format!("touch {}", fx.marker().display());
        let error = fx
            .launcher
            .launch(
                &ledger,
                &run_id(),
                &LIMITS,
                fx.bwrap_sh(&script, SpawnIo::default()),
            )
            .await
            .expect_err("a refused running record must abort the launch");
        assert!(
            error.to_string().contains("running record refused"),
            "{error}"
        );
        assert_eq!(
            ledger.states(),
            [ProcState::Spawning, ProcState::Gated, ProcState::Exited]
        );
        assert_never_gated(&fx, &ledger);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_barrier_at_the_last_wait_holds_the_byte() {
        let fx = Fixture::new();
        let ledger = Ledger::default();
        let barrier = fx
            .runtime
            .failpoints()
            .barrier(Point::LaneProcessAfterSpawnBeforeGate);
        let script = format!("touch {}", fx.marker().display());
        let id = run_id();
        let launch = fx.launcher.launch(
            &ledger,
            &id,
            &LIMITS,
            fx.bwrap_sh(&script, SpawnIo::default()),
        );
        tokio::pin!(launch);
        tokio::select! {
            _ = &mut launch => panic!("launch finished past an armed barrier"),
            () = barrier.reached() => {}
        }
        assert_eq!(
            ledger.last().state,
            ProcState::Running,
            "the record precedes the wait"
        );
        assert!(!ledger.1.written.load(Ordering::SeqCst));
        assert!(!fx.marker().exists());

        barrier.release();
        let mut launched = launch.await.expect("launch");
        assert!(ledger.1.written.load(Ordering::SeqCst));
        assert!(launched.child.wait().await.expect("wait").success());
        assert!(fx.marker().exists());
        fx.launcher
            .finish(&ledger, &mut launched.identity)
            .await
            .expect("finish");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn lease_expiry_at_the_last_wait_aborts_without_the_byte() {
        let clock = Arc::new(FakeBootClock::new(1_000));
        let fx = Fixture::with_clock(clock.clone());
        let ledger = Ledger(
            Mutex::default(),
            Gate {
                lease_until_ms: Some(2_000),
                ..Gate::default()
            },
        );
        let barrier = fx
            .runtime
            .failpoints()
            .barrier(Point::LaneProcessAfterSpawnBeforeGate);
        let script = format!("touch {}", fx.marker().display());
        let id = run_id();
        let launch = fx.launcher.launch(
            &ledger,
            &id,
            &LIMITS,
            fx.bwrap_sh(&script, SpawnIo::default()),
        );
        tokio::pin!(launch);
        tokio::select! {
            _ = &mut launch => panic!("launch finished past an armed barrier"),
            () = barrier.reached() => {}
        }
        clock.advance(Duration::from_secs(1));
        barrier.release();
        let error = launch.await.expect_err("the decisive check aborts");
        assert!(error.to_string().contains("lease expired"), "{error}");
        assert_eq!(
            ledger.states(),
            [
                ProcState::Spawning,
                ProcState::Gated,
                ProcState::Running,
                ProcState::Exited
            ]
        );
        assert_never_gated(&fx, &ledger);
    }

    /// Reports `WouldBlock` once; waiting for writability moves the clock past the lease.
    struct WouldBlockOnce {
        clock: Arc<FakeBootClock>,
        blocked: AtomicBool,
        writes: std::sync::atomic::AtomicUsize,
    }

    impl GateStream for WouldBlockOnce {
        fn try_write(&self, buf: &[u8]) -> std::io::Result<usize> {
            if !self.blocked.swap(true, Ordering::SeqCst) {
                return Err(std::io::ErrorKind::WouldBlock.into());
            }
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(buf.len())
        }

        async fn writable(&self) -> std::io::Result<()> {
            self.clock.advance(Duration::from_secs(5));
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_would_block_gate_write_revalidates_before_retrying() {
        for (lease, expect_written) in [(2_000, false), (60_000, true)] {
            let clock = Arc::new(FakeBootClock::new(1_000));
            let stream = WouldBlockOnce {
                clock: clock.clone(),
                blocked: AtomicBool::new(false),
                writes: Default::default(),
            };
            let permit = GatePermit {
                guard: None,
                lease_until_ms: Some(lease),
                written: Arc::default(),
            };
            let result = write_gate_byte(clock.as_ref(), &permit, &stream).await;
            assert_eq!(result.is_ok(), expect_written, "lease {lease}: {result:?}");
            assert_eq!(permit.written.load(Ordering::SeqCst), expect_written);
            assert_eq!(
                stream.writes.load(Ordering::SeqCst),
                usize::from(expect_written),
                "the retry wrote past an expired lease"
            );
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn renewal_cannot_land_between_check_and_byte() {
        let fx = Fixture::new();
        let g3 = Arc::new(tokio::sync::Mutex::new(()));
        let ledger = Ledger(
            Mutex::default(),
            Gate {
                lock: Some(g3.clone()),
                lease_until_ms: Some(SystemBootClock.now_ms() + 600_000),
                ..Gate::default()
            },
        );
        let barrier = fx
            .runtime
            .failpoints()
            .barrier(Point::LaneProcessAfterSpawnBeforeGate);
        let id = run_id();
        let launch = fx.launcher.launch(
            &ledger,
            &id,
            &LIMITS,
            fx.bwrap_sh("true", SpawnIo::default()),
        );
        tokio::pin!(launch);
        tokio::select! {
            _ = &mut launch => panic!("launch finished past an armed barrier"),
            () = barrier.reached() => {}
        }
        assert!(
            g3.try_lock().is_err(),
            "the permit holds G3 through the last wait"
        );
        let renew = {
            let (g3, written) = (g3.clone(), ledger.1.written.clone());
            tokio::spawn(async move {
                let _g3 = g3.lock().await;
                written.load(Ordering::SeqCst)
            })
        };
        tokio::task::yield_now().await;
        assert!(
            !renew.is_finished(),
            "a renewal committed while the permit was held"
        );

        barrier.release();
        let mut launched = launch.await.expect("launch");
        assert!(
            renew.await.expect("renew"),
            "the renewal committed before the gate byte"
        );
        assert!(launched.child.wait().await.expect("wait").success());
        fx.launcher
            .finish(&ledger, &mut launched.identity)
            .await
            .expect("finish");
    }

    /// A fresh cgroup at `path` holding one `sleep 600`.
    fn occupied(path: &Path) -> std::process::Child {
        std::fs::create_dir(path).expect("cgroup");
        let child = std::process::Command::new("/bin/sleep")
            .arg("600")
            .spawn()
            .expect("sleep");
        std::fs::write(path.join("cgroup.procs"), child.id().to_string()).expect("join");
        child
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn reap_prefix_kills_and_removes_only_that_prefixs_git_runs() {
        let fx = Fixture::new();
        let runs = CgroupRoot::ensure()
            .expect("delegated cgroup v2")
            .runs
            .clone();
        let (prefix, other) = (run_id(), run_id());
        let cgroup = |prefix: Option<&str>| runs.join(format!("run-{}", git_run_id(prefix)));
        let (live, empty) = (cgroup(Some(&prefix)), cgroup(Some(&prefix)));
        let (foreign, unprefixed) = (cgroup(Some(&other)), cgroup(None));
        let mut live_child = occupied(&live);
        let mut foreign_child = occupied(&foreign);
        std::fs::create_dir(&empty).expect("empty");
        std::fs::create_dir(&unprefixed).expect("unprefixed");

        assert_eq!(fx.launcher.reap_prefix(&prefix).await.expect("reap"), 2);
        assert!(!live.exists() && !empty.exists());
        assert!(!live_child.wait().expect("reap").success(), "killed");
        assert!(
            RunCgroup::at(&foreign)
                .expect("foreign")
                .populated()
                .expect("events")
        );
        assert!(unprefixed.exists());
        assert_eq!(fx.launcher.reap_prefix(&prefix).await.expect("again"), 0);
        assert!(
            fx.launcher.reap_prefix("").await.is_err(),
            "an empty prefix matches every run"
        );

        foreign_child.kill().expect("kill");
        foreign_child.wait().expect("wait");
        let foreign = RunCgroup::at(&foreign).expect("foreign");
        foreign.exited().await.expect("exited");
        foreign.remove().expect("rmdir");
        std::fs::remove_dir(&unprefixed).expect("rmdir");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn unowned_populated_runs_names_only_populated_lane_runs_without_a_row() {
        let runs = &CgroupRoot::ensure().expect("delegated cgroup v2").runs;
        let cgroup = |id: String| runs.join(format!("run-{id}"));
        let (unowned, owned) = (cgroup(run_id()), cgroup(run_id()));
        let (git, empty) = (cgroup(git_run_id(None)), cgroup(run_id()));
        let mut children = [&unowned, &owned, &git].map(|path| occupied(path));
        std::fs::create_dir(&empty).expect("empty");

        let ledgered = std::collections::HashSet::from([owned.clone()]);
        let found = LaneLauncher::unowned_populated_runs(&ledgered).expect("scan");
        let alive = children
            .iter_mut()
            .all(|child| child.try_wait().expect("try_wait").is_none());
        for child in &mut children {
            child.kill().expect("kill");
            child.wait().expect("wait");
        }
        assert!(alive, "the scan kills nothing");
        assert!(empty.exists(), "the scan removes nothing");
        assert!(found.contains(&unowned), "{found:?}");
        for accepted in [&owned, &git, &empty] {
            assert!(!found.contains(accepted), "{accepted:?} in {found:?}");
        }
        for path in [unowned, owned, git, empty] {
            let cgroup = RunCgroup { path };
            cgroup.exited().await.expect("exited");
            cgroup.remove().expect("rmdir");
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_foreign_connector_never_receives_the_gate() {
        let fx = Fixture::new();
        let ledger = Ledger::default();
        let foreign = Arc::new(Mutex::new(None));
        let inner = fx.bwrap_sh(
            &format!("touch {}", fx.marker().display()),
            SpawnIo::default(),
        );
        let spawn: ShimSpawn = {
            let foreign = foreign.clone();
            Box::new(move |prefix| {
                let at = prefix
                    .iter()
                    .position(|arg| arg == SHIM_ARG)
                    .expect("shim arg");
                let gate = prefix[at + 2].to_str().expect("gate name").to_owned();
                let mut stream = sys::connect_gate(&gate)?;
                stream.write_all(b"R")?;
                *foreign.lock() = Some(stream);
                inner(prefix)
            })
        };
        let mut launched = fx
            .launcher
            .launch(&ledger, &run_id(), &LIMITS, spawn)
            .await
            .expect("launch ignores the impostor");
        assert!(launched.child.wait().await.expect("wait").success());
        fx.launcher
            .finish(&ledger, &mut launched.identity)
            .await
            .expect("finish");
        let mut stream = foreign.lock().take().expect("foreign stream");
        let mut byte = Vec::new();
        // Dropped unread, the impostor sees EOF or a reset; either way never a gate byte.
        match stream.read_to_end(&mut byte) {
            Ok(_) => {}
            Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset),
        }
        assert!(byte.is_empty(), "the impostor got {byte:?}");
        assert!(fx.marker().exists());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn crash_while_shim_holds_before_join_never_execs() {
        let fx = Fixture::new();
        let ledger = Ledger::default();
        fx.runtime
            .failpoints()
            .crash(Point::LaneProcessShimBeforeJoin);
        let script = format!("touch {}", fx.marker().display());
        let error = fx
            .launcher
            .launch(
                &ledger,
                &run_id(),
                &LIMITS,
                fx.bwrap_sh(&script, SpawnIo::default()),
            )
            .await
            .expect_err("crash");
        assert!(error.to_string().contains("shim_before_join"), "{error}");
        let mut row = ledger.last();
        assert_eq!(row.state, ProcState::Spawning);
        assert!(row.cgroup_path.exists());
        fx.launcher
            .recover(&ledger, &mut row, false)
            .await
            .expect("recover");
        assert!(!row.cgroup_path.exists());
        assert!(!fx.marker().exists());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn terminate_reaches_setsid_double_forked_term_ignoring_descendant() {
        let fx = Fixture::new();
        let ledger = Ledger::default();
        // Plain sh (no bwrap pid namespace teardown), so only cgroup.kill can reach the descendant.
        let spawn: ShimSpawn = Box::new(|prefix| {
            let (launcher, rest) = prefix.split_first().expect("prefix");
            let child = tokio::process::Command::new(launcher)
                .args(rest)
                .args(["/bin/sh", "-c"])
                .arg("trap '' TERM; setsid /bin/sh -c 'sleep 600 & echo ready; wait' & wait")
                .stdout(Stdio::piped())
                .spawn()?;
            Ok(ContainedChild {
                child,
                mode: ContainmentMode::Contained,
            }
            .into())
        });
        let mut launched = fx
            .launcher
            .launch(&ledger, &run_id(), &LIMITS, spawn)
            .await
            .expect("launch");
        let stdout = launched.child.stdout.take().expect("stdout");
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        loop {
            match lines.next_line().await.expect("line") {
                Some(line) if line.ends_with("ready") => break,
                Some(_) => continue,
                None => panic!("lane exited before ready"),
            }
        }

        let procs =
            std::fs::read_to_string(launched.cgroup.path().join("cgroup.procs")).expect("procs");
        let observed: Vec<(i32, String)> = procs
            .lines()
            .filter_map(|pid| pid.parse().ok())
            .filter_map(|pid| start_identity(pid).map(|start| (pid, start)))
            .collect();
        assert!(
            observed.len() >= 3,
            "expected shim sh, setsid sh and sleep: {observed:?}"
        );

        fx.launcher
            .terminate(&launched.identity, Some(&launched.pidfd))
            .await
            .expect("terminate");
        assert!(
            !launched.cgroup.populated().expect("events"),
            "populated=0 before GC"
        );
        // A killed process leaves its cgroup a moment before it stops counting as running.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        for (pid, start) in &observed {
            while running(*pid, start) {
                assert!(std::time::Instant::now() < deadline, "pid {pid} survived");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        fx.launcher
            .finish(&ledger, &mut launched.identity)
            .await
            .expect("finish");
        assert!(!launched.cgroup.exists());
        let _ = launched.child.wait().await;
    }

    struct FailingLedger;

    impl ProcLedger for FailingLedger {
        fn record<'a>(&'a self, _identity: &'a ProcIdentity) -> Io<'a, Result<(), DaemonError>> {
            Box::pin(async { Err(containment("ledger write failed")) })
        }
    }

    fn unlaunched_row(boot_id: &str) -> ProcIdentity {
        ProcIdentity {
            cgroup_path: CgroupRoot::ensure()
                .expect("delegated cgroup v2")
                .runs
                .join(format!("run-{}", run_id())),
            shim_pid: None,
            start_identity: None,
            boot_id: boot_id.to_owned(),
            state: ProcState::Gated,
            exited_at_ms: None,
        }
    }

    #[test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    fn setup_refuses_a_foreign_pid_and_never_migrates_it() {
        let root = CgroupRoot::ensure().expect("delegated cgroup v2");
        let mut foreign = std::process::Command::new("/bin/sleep")
            .arg("600")
            .spawn()
            .expect("foreign process");
        let pid = i32::try_from(foreign.id()).expect("pid");
        let before = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).expect("cgroup");
        let refused = CgroupRoot::setup();
        let after = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).expect("cgroup");
        foreign.kill().expect("kill foreign");
        foreign.wait().expect("reap foreign");
        match refused {
            Err(DaemonError::Containment(message)) => {
                assert!(message.contains(&format!("pid {pid} ")), "{message}");
            }
            other => panic!("setup accepted a shared cgroup: {other:?}"),
        }
        assert_eq!(before, after, "setup migrated a foreign pid");
        assert_eq!(CgroupRoot::setup().expect("exclusive again"), *root);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn terminate_signals_the_spawn_pidfd_never_the_recorded_pid() {
        let fx = Fixture::new();
        let ledger = Ledger::default();
        let termed = fx.root.join("termed");
        let script = format!(
            "trap 'touch {}; exit 0' TERM; echo ready; while :; do sleep 1 & wait; done",
            termed.display()
        );
        let spawn: ShimSpawn = Box::new(move |prefix| {
            let (launcher, rest) = prefix.split_first().expect("prefix");
            let child = tokio::process::Command::new(launcher)
                .args(rest)
                .args(["/bin/sh", "-c", &script])
                .stdout(Stdio::piped())
                .spawn()?;
            Ok(ContainedChild {
                child,
                mode: ContainmentMode::Contained,
            }
            .into())
        });
        let mut launched = fx
            .launcher
            .launch(&ledger, &run_id(), &LIMITS, spawn)
            .await
            .expect("launch");
        let stdout = launched.child.stdout.take().expect("stdout");
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while !lines
            .next_line()
            .await
            .expect("line")
            .expect("lane exited before ready")
            .ends_with("ready")
        {}
        // The recorded pid now names an unrelated live process, as after pid reuse.
        let mut decoy = std::process::Command::new("/bin/sleep")
            .arg("600")
            .spawn()
            .expect("decoy");
        let decoy_pid = i32::try_from(decoy.id()).expect("pid");
        let decoy_start = start_identity(decoy_pid).expect("decoy start");
        let mut identity = launched.identity.clone();
        identity.shim_pid = Some(decoy_pid);
        identity.start_identity = Some(decoy_start.clone());

        let terminated = fx
            .launcher
            .terminate(&identity, Some(&launched.pidfd))
            .await;
        let decoy_alive = running(decoy_pid, &decoy_start);
        decoy.kill().expect("kill decoy");
        decoy.wait().expect("reap decoy");
        terminated.expect("terminate");
        assert!(decoy_alive, "TERM reached the recorded raw pid");
        assert!(termed.exists(), "TERM never reached the shim via its pidfd");
        fx.launcher
            .finish(&ledger, &mut launched.identity)
            .await
            .expect("finish");
        let _ = launched.child.wait().await;
    }

    #[test]
    fn only_a_change_between_readable_boot_ids_is_a_reboot() {
        assert!(rebooted("boot-a", "boot-b"));
        assert!(!rebooted("boot-a", "boot-a"));
        assert!(!rebooted("", "boot-b"));
        assert!(!rebooted("boot-a", ""));
        assert!(!rebooted(" \n", "boot-b"));
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_blank_boot_id_never_proves_exit() {
        let current = SystemBootClock.boot_id();
        let fake = Arc::new(FakeBootClock::new(0));
        fake.reboot("");
        let unreadable_now = LaneLauncher::new(&MeshRuntime::new(fake)).expect("launcher");
        let real =
            LaneLauncher::new(&MeshRuntime::new(Arc::new(SystemBootClock))).expect("launcher");
        for (launcher, mut row) in [
            (&real, unlaunched_row("")),
            (&unreadable_now, unlaunched_row(&current)),
        ] {
            let ledger = Ledger::default();
            let before = row.clone();
            assert!(launcher.finish(&ledger, &mut row).await.is_err());
            assert!(launcher.recover(&ledger, &mut row, false).await.is_err());
            assert!(ledger.states().is_empty(), "exit recorded without proof");
            assert_eq!(row, before);
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn finish_mutates_identity_only_after_the_ledger_commits() {
        let launcher =
            LaneLauncher::new(&MeshRuntime::new(Arc::new(SystemBootClock))).expect("launcher");
        let mut row = unlaunched_row("an-earlier-boot");
        let before = row.clone();
        let error = launcher
            .finish(&FailingLedger, &mut row)
            .await
            .expect_err("ledger failure surfaces");
        assert!(error.to_string().contains("ledger write failed"), "{error}");
        assert_eq!(
            row, before,
            "identity changed although the ledger refused it"
        );
    }
}
