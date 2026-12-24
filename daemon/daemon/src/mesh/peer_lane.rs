//! B7 · peer-side lane state machine: start, renew, watchdog, `out`/`NoChange`, `CancelAck`.
//!
//! `dispatch_worktrees.state`: `starting` → `launching` (exec reserved) → `running` → `returning` →
//! `returned | no_change`, or `cancel_requested` → `cancelled`, `expired` (lease lapsed) and `failed`.
//! Every origin check and fence comparison runs inside the writer transaction before any mutation.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use akort_mesh::canon;
use ed25519_dalek::SigningKey;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::watch;
use tonic::{Request, Status};

use super::bundle::{self, BundlePlan};
use super::dispatch::{DispatchHost, PEER_RPC_DEADLINE, UPLOAD_DEADLINE};
#[cfg(any(test, feature = "mesh-test-hooks"))]
use super::failpoint::Point;
use super::lane_process::{
    self, CgroupRoot, GatePermit, LaneLauncher, Launched, ProcLedger, RunLimits,
};
use super::quarantine::{self, AttemptBinding, AttemptKey};
use super::worktree_pool::{Slot, WorktreePool};
use super::{ConnCtx, LaneLaunch, ProcIdentity, ProcState, QuarantineDirection, RemoteLaneRunner};
use crate::Io;
use crate::containment::{ContainmentPolicy, SpawnIo, WorkerSandboxSpec, ensure_agent_socket_dir};
use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::v1;

pub const PEER_LANES_DISABLED: &str =
    "peer lanes are disabled: start akortd with --mesh-lanes (or install them in-process)";
pub const NO_LANE_COMMAND: &str = "no peer lane agent command is configured";
const RETURN_BACKOFF: Duration = Duration::from_secs(10);
const MAX_DIRTY_PATHS: usize = 32;
const MAX_FAILURE_DETAIL: usize = 1024;

fn refused(message: impl Into<String>) -> DaemonError {
    DaemonError::Invalid(message.into())
}

fn denied(message: impl Into<String>) -> Status {
    Status::permission_denied(message.into())
}

fn internal(error: impl std::fmt::Display) -> Status {
    Status::internal(error.to_string())
}

/// `peer_outbox.message_id` of the one `CancelAck` per `(dispatch, fence)`.
pub fn cancel_ack_id(dispatch_id: &str, dispatch_fence: u64) -> String {
    format!("cancel_ack:{dispatch_id}:{dispatch_fence}")
}

pub fn heartbeat_id(dispatch_id: &str, dispatch_fence: u64, seq: u64) -> String {
    format!("heartbeat:{dispatch_id}:{dispatch_fence}:{seq}")
}

fn sql_u64(value: i64) -> Result<u64, DaemonError> {
    u64::try_from(value).map_err(|_| refused("negative fence value in dispatch_worktrees"))
}

fn sql_i64(value: u64) -> Result<i64, DaemonError> {
    i64::try_from(value).map_err(|_| refused("fence value exceeds i64"))
}

/// The one accessor for a peer dispatch's `(origin_env_id, owner_epoch, dispatch_fence)`; B8 checks against it.
pub(crate) fn current_fence(
    sql: &Connection,
    dispatch_id: &str,
) -> Result<Option<(String, u64, u64)>, DaemonError> {
    sql.query_row(
        "SELECT origin_env_id, owner_epoch, dispatch_fence FROM dispatch_worktrees WHERE dispatch_id = ?1",
        params![dispatch_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?)),
    )
    .optional()?
    .map(|(origin, epoch, fence)| Ok((origin, sql_u64(epoch)?, sql_u64(fence)?)))
    .transpose()
}

/// Moves `origin`'s dispatch to `(owner_epoch, dispatch_fence)`; `false` when either would decrease.
pub(crate) fn advance_fence(
    sql: &Connection,
    dispatch_id: &str,
    origin_env_id: &str,
    owner_epoch: u64,
    dispatch_fence: u64,
) -> Result<bool, DaemonError> {
    let moved = sql.execute(
        "UPDATE dispatch_worktrees SET owner_epoch = ?3, dispatch_fence = ?4
         WHERE dispatch_id = ?1 AND origin_env_id = ?2 AND owner_epoch <= ?3 AND dispatch_fence <= ?4",
        params![
            dispatch_id,
            origin_env_id,
            sql_i64(owner_epoch)?,
            sql_i64(dispatch_fence)?
        ],
    )?;
    Ok(moved == 1)
}

/// Which pinned origins may start lanes here, under which trust profiles, and how many at once.
/// `None` admits any live pinned peer (or any valid profile); the pin itself is always required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptPolicy {
    pub origins: Option<BTreeSet<String>>,
    pub trust_profiles: Option<BTreeSet<String>>,
    pub max_concurrent: u32,
}

impl Default for AcceptPolicy {
    fn default() -> Self {
        Self {
            origins: None,
            trust_profiles: None,
            max_concurrent: 2,
        }
    }
}

impl AcceptPolicy {
    pub fn check(&self, origin: &str, trust_profile: &str, active: u32) -> Result<(), DaemonError> {
        if self
            .origins
            .as_ref()
            .is_some_and(|set| !set.contains(origin))
        {
            return Err(refused(format!(
                "peer lanes from {origin} are not accepted"
            )));
        }
        if self
            .trust_profiles
            .as_ref()
            .is_some_and(|set| !set.contains(trust_profile))
        {
            return Err(refused(format!(
                "trust profile {trust_profile} is not accepted"
            )));
        }
        if active >= self.max_concurrent {
            return Err(refused("peer lane capacity is exhausted"));
        }
        Ok(())
    }
}

/// The program a peer lane runs inside its contained worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneCommand {
    pub program: OsString,
    pub args: Vec<OsString>,
}

/// The production launch spec: the lane's slot tree as the worker's worktree, its own agent socket dir.
pub struct ContainedAgentRunner {
    pub state_dir: PathBuf,
}

impl RemoteLaneRunner for ContainedAgentRunner {
    fn launch_spec(&self, launch: &LaneLaunch) -> Result<WorkerSandboxSpec, DaemonError> {
        let sock_dir = ensure_agent_socket_dir(&self.state_dir, &launch.agent_id)
            .map_err(|error| DaemonError::Containment(error.to_string()))?;
        Ok(WorkerSandboxSpec::new(
            launch.agent_id.clone(),
            &launch.worktree_path,
            sock_dir,
        ))
    }
}

/// One return upload: an `out` bundle file with its attestation, or a bundle-less `NoChange`.
#[derive(Debug, Clone, PartialEq)]
pub struct ReturnUpload {
    pub dispatch_id: String,
    pub bundle: Option<PathBuf>,
    pub metadata: v1::bundle_chunk::Metadata,
}

/// Peer-to-origin delivery; production goes through `peer_router`, gates may observe it in-process.
pub trait PeerLink: Send + Sync {
    fn deliver<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        env_id: &'a str,
        message_id: &'a str,
        payload: v1::PeerPayload,
    ) -> Io<'a, Result<(), Status>>;

    fn return_lane<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        env_id: &'a str,
        upload: ReturnUpload,
    ) -> Io<'a, Result<v1::BundleReceipt, Status>>;
}

pub struct MeshPeerLink;

impl PeerLink for MeshPeerLink {
    fn deliver<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        env_id: &'a str,
        message_id: &'a str,
        payload: v1::PeerPayload,
    ) -> Io<'a, Result<(), Status>> {
        Box::pin(async move {
            super::peer_router::send_peer_message(daemon, env_id, message_id, payload)
                .await
                .map(|_| ())
        })
    }

    fn return_lane<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        env_id: &'a str,
        upload: ReturnUpload,
    ) -> Io<'a, Result<v1::BundleReceipt, Status>> {
        Box::pin(async move {
            let chunks: Vec<v1::BundleChunk> = match &upload.bundle {
                Some(_) => Vec::new(),
                None => vec![v1::BundleChunk {
                    dispatch_id: upload.dispatch_id.clone(),
                    ordinal: 0,
                    data: Vec::new(),
                    final_chunk: true,
                    metadata: Some(upload.metadata.clone()),
                }],
            };
            let mut client = super::peer_router::peer_client(daemon, env_id).await?;
            let result = match upload.bundle {
                Some(path) => {
                    let stream = bundle::chunks(&path, &upload.dispatch_id, Some(upload.metadata))
                        .map_err(Status::from)?
                        .map_while(Result::ok);
                    client.return_lane_bundle(tokio_stream::iter(stream)).await
                }
                None => client.return_lane_bundle(tokio_stream::iter(chunks)).await,
            };
            if result
                .as_ref()
                .is_err_and(|status| status.code() == tonic::Code::Unavailable)
            {
                daemon.mesh().peer_router().invalidate(env_id);
            }
            result.map(tonic::Response::into_inner)
        })
    }
}

/// How a lane's processes are proven gone: an S7 exit proof, or an exec reservation that never happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitProof {
    Run(ProcIdentity),
    NeverLaunched { at_ms: i64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneExit {
    pub proof: ExitProof,
    pub exit_code: Option<i32>,
}

/// The driver's shared handles for one admitted dispatch; registered before `reserve_launch`.
struct LiveLane {
    /// The committed lease; renew publishes it and the lease timer re-arms from it.
    lease: watch::Sender<i64>,
    /// Flipped after a committed cancel or `→ stopping`; the driver kills the lane and `drain_attached` its commands.
    kill: watch::Sender<bool>,
    /// The daemon-owned launcher returned or can no longer be entered (refused reservation); NeverLaunched needs it.
    joined: std::sync::atomic::AtomicBool,
    /// The gate permit's `written` flag of this lane's launch, once `release_gate` committed.
    written: Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>,
    done: watch::Sender<bool>,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    #[cfg(test)]
    admission_closed: watch::Sender<bool>,
}

impl LiveLane {
    fn new(lease_expires_at_ms: i64) -> Arc<Self> {
        Arc::new(Self {
            lease: watch::channel(lease_expires_at_ms).0,
            kill: watch::channel(false).0,
            joined: std::sync::atomic::AtomicBool::new(false),
            written: Mutex::new(None),
            done: watch::channel(false).0,
            tasks: Mutex::new(Vec::new()),
            #[cfg(test)]
            admission_closed: watch::channel(false).0,
        })
    }

    fn kill(&self) {
        self.kill.send_replace(true);
    }

    /// Publishes a committed lease; committed leases only grow, so an older value never replaces a newer one.
    fn publish_lease(&self, at: i64) {
        self.lease.send_if_modified(|lease| {
            let newer = at > *lease;
            if newer {
                *lease = at;
            }
            newer
        });
    }
}

/// One dispatch's return upload: the slot guard the finalize and delivery tasks hold, and `upload_cancel`.
struct Upload {
    guard: Arc<tokio::sync::Mutex<()>>,
    cancel: watch::Sender<bool>,
    done: watch::Sender<bool>,
}

/// Where a test parks `finalize_return`: before it reads the slot, or after the bundle is durable and before the commit.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinalizeAt {
    Start,
    BeforeCommit,
}

/// A test-only park point: signals `reached`, then waits for `release`.
#[cfg(any(test, feature = "mesh-test-hooks"))]
pub struct TestHold {
    reached: watch::Sender<bool>,
    release: watch::Sender<bool>,
}

#[cfg(any(test, feature = "mesh-test-hooks"))]
impl TestHold {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reached: watch::channel(false).0,
            release: watch::channel(false).0,
        })
    }

    async fn hold(&self) {
        self.reached.send_replace(true);
        let _ = self.release.subscribe().wait_for(|go| *go).await;
    }

    pub async fn reached(&self) {
        let _ = self.reached.subscribe().wait_for(|at| *at).await;
    }

    pub fn release(&self) {
        self.release.send_replace(true);
    }
}

/// Where a test parks the lane ledger: before (`after == false`) or after the record of `state` commits.
#[cfg(test)]
#[derive(Clone)]
struct RecordHold {
    state: ProcState,
    after: bool,
    hold: Arc<TestHold>,
}

/// The peer-lane host installed into `MeshHost`; paths come from B5's `LaneLayout`.
pub struct PeerLanes {
    pub policy: AcceptPolicy,
    pub runner: Arc<dyn RemoteLaneRunner>,
    pub command: Option<LaneCommand>,
    pub limits: RunLimits,
    pub link: Arc<dyn PeerLink>,
    host: HostFactory,
    live: Mutex<HashMap<String, Arc<LiveLane>>>,
    /// Set by [`boot_reconcile`]; until then Start, Renew and Cancel refuse with UNAVAILABLE.
    ready: std::sync::atomic::AtomicBool,
    /// Outbox rows `(dest, message_id)` selected for delivery and not yet finished; never held across a send.
    flushing: Mutex<HashSet<(String, String)>>,
    /// Bumped after every peer-lane commit and staged-attempt GC pass; gates wait on it.
    progress: watch::Sender<u64>,
    gc_running: AtomicBool,
    reclaim_running: AtomicBool,
    /// G3: one lock per dispatch serializing gate bytes, cancel, the watchdog, `→ returning` and renew.
    gates: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    uploads: Mutex<HashMap<String, Arc<Upload>>>,
    #[cfg(test)]
    record_hold: Mutex<Option<RecordHold>>,
    #[cfg(test)]
    finalize_hold: Mutex<Option<(FinalizeAt, Arc<TestHold>)>>,
    #[cfg(test)]
    cancel_hold: Mutex<Option<Arc<TestHold>>>,
    #[cfg(test)]
    release_hold: Mutex<Option<(String, Arc<TestHold>)>>,
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    settle_hold: Mutex<Option<(String, Arc<TestHold>)>>,
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    reserve_hold: Mutex<Option<(String, Arc<TestHold>)>>,
    /// Pending return attempts so far; bumped after the backoff deadline is armed.
    #[cfg(test)]
    pending_returns: watch::Sender<u64>,
}

/// Takes and parks on `armed` when it names `dispatch_id`.
#[cfg(any(test, feature = "mesh-test-hooks"))]
async fn park_at(armed: &Mutex<Option<(String, Arc<TestHold>)>>, dispatch_id: &str) {
    let hold = {
        let mut armed = armed.lock();
        match armed.as_ref() {
            Some((id, _)) if id == dispatch_id => armed.take().map(|(_, hold)| hold),
            _ => None,
        }
    };
    if let Some(hold) = hold {
        hold.hold().await;
    }
}

/// Builds the B5 layout per call; held as a factory so the runtime never owns a daemon handle.
pub type HostFactory =
    Arc<dyn Fn(&Arc<AkortDaemon>) -> Result<DispatchHost, DaemonError> + Send + Sync>;

pub const DEFAULT_LIMITS: RunLimits = RunLimits {
    memory_bytes: 2 * 1024 * 1024 * 1024,
    pids: 256,
    cpu_millicores: 1000,
    fsize_bytes: None,
    nofile: Some(1024),
};

impl PeerLanes {
    pub fn new(
        policy: AcceptPolicy,
        runner: Arc<dyn RemoteLaneRunner>,
        command: Option<LaneCommand>,
        limits: RunLimits,
        link: Arc<dyn PeerLink>,
    ) -> Self {
        Self {
            policy,
            runner,
            command,
            limits,
            link,
            host: Arc::new(DispatchHost::for_daemon),
            live: Mutex::new(HashMap::new()),
            ready: std::sync::atomic::AtomicBool::new(false),
            flushing: Mutex::new(HashSet::new()),
            progress: watch::channel(0).0,
            gc_running: AtomicBool::new(false),
            reclaim_running: AtomicBool::new(false),
            gates: Mutex::new(HashMap::new()),
            uploads: Mutex::new(HashMap::new()),
            #[cfg(test)]
            record_hold: Mutex::new(None),
            #[cfg(test)]
            finalize_hold: Mutex::new(None),
            #[cfg(test)]
            cancel_hold: Mutex::new(None),
            #[cfg(test)]
            release_hold: Mutex::new(None),
            #[cfg(any(test, feature = "mesh-test-hooks"))]
            settle_hold: Mutex::new(None),
            #[cfg(any(test, feature = "mesh-test-hooks"))]
            reserve_hold: Mutex::new(None),
            #[cfg(test)]
            pending_returns: watch::channel(0).0,
        }
    }

    /// The dispatch's upload control, created on first use by its finalize or delivery task.
    fn upload(&self, dispatch_id: &str) -> Arc<Upload> {
        self.uploads
            .lock()
            .entry(dispatch_id.to_owned())
            .or_insert_with(|| {
                Arc::new(Upload {
                    guard: Arc::default(),
                    cancel: watch::channel(false).0,
                    done: watch::channel(false).0,
                })
            })
            .clone()
    }

    fn end_upload(&self, dispatch_id: &str) {
        if let Some(upload) = self.uploads.lock().remove(dispatch_id) {
            upload.done.send_replace(true);
        }
    }

    fn cancel_upload(&self, dispatch_id: &str) {
        if let Some(upload) = self.uploads.lock().get(dispatch_id) {
            upload.cancel.send_replace(true);
        }
    }

    #[cfg(test)]
    async fn finalize_point(&self, at: FinalizeAt) {
        let hold = {
            let mut armed = self.finalize_hold.lock();
            match armed.as_ref() {
                Some((point, _)) if *point == at => armed.take().map(|(_, hold)| hold),
                _ => None,
            }
        };
        if let Some(hold) = hold {
            hold.hold().await;
        }
    }

    #[cfg(test)]
    async fn cancel_point(&self) {
        let hold = self.cancel_hold.lock().take();
        if let Some(hold) = hold {
            hold.hold().await;
        }
    }

    #[cfg(test)]
    async fn release_point(&self, dispatch_id: &str) {
        let hold = {
            let mut armed = self.release_hold.lock();
            match armed.as_ref() {
                Some((id, _)) if id == dispatch_id => armed.take().map(|(_, hold)| hold),
                _ => None,
            }
        };
        if let Some(hold) = hold {
            hold.hold().await;
        }
    }

    /// Changes after every peer-lane commit (and staged-attempt GC pass); gates await it instead of polling.
    pub fn progress(&self) -> watch::Receiver<u64> {
        self.progress.subscribe()
    }

    fn bump(&self) {
        self.progress.send_modify(|n| *n += 1);
    }

    /// Parks the next `settle_terminal` of `dispatch_id` before its write, after the exit proof.
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    pub fn hold_before_settle_terminal(&self, dispatch_id: &str) -> Arc<TestHold> {
        let hold = TestHold::new();
        *self.settle_hold.lock() = Some((dispatch_id.to_owned(), hold.clone()));
        hold
    }

    #[cfg(any(test, feature = "mesh-test-hooks"))]
    async fn settle_point(&self, dispatch_id: &str) {
        park_at(&self.settle_hold, dispatch_id).await;
    }

    /// Parks `dispatch_id`'s launch task after its admit committed and the Start was answered, before `reserve_launch`.
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    pub fn hold_before_reserve_launch(&self, dispatch_id: &str) -> Arc<TestHold> {
        let hold = TestHold::new();
        *self.reserve_hold.lock() = Some((dispatch_id.to_owned(), hold.clone()));
        hold
    }

    #[cfg(not(any(test, feature = "mesh-test-hooks")))]
    async fn settle_point(&self, _dispatch_id: &str) {}

    /// The dispatch's G3 gate lock; every caller for one dispatch id shares the same mutex.
    pub fn dispatch_gate(&self, dispatch_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.gates
            .lock()
            .entry(dispatch_id.to_owned())
            .or_default()
            .clone()
    }

    /// Forgets a terminal dispatch's gate; a re-created one only guards records a terminal row never matches.
    fn drop_gate(&self, dispatch_id: &str) {
        self.gates.lock().remove(dispatch_id);
    }

    fn require_ready(&self) -> Result<(), Status> {
        match self.ready.load(std::sync::atomic::Ordering::Acquire) {
            true => Ok(()),
            false => Err(Status::unavailable("peer lanes are reconciling after boot")),
        }
    }

    /// Simulates a daemon crash for gates: supervisors stop without proving exit, lane processes keep running.
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    pub fn abandon_supervisors(&self) {
        for (_, live) in self.live.lock().drain() {
            for handle in live.tasks.lock().drain(..) {
                handle.abort();
            }
        }
    }

    /// In-process gates supply a host built on their own launcher.
    pub fn with_host(mut self, host: HostFactory) -> Self {
        self.host = host;
        self
    }

    /// akortd's `--mesh-lanes` host: pinned peers only, a cap of 2, and no agent command (harness wiring comes later).
    pub fn default_for(daemon: &AkortDaemon) -> Arc<Self> {
        Arc::new(Self::new(
            AcceptPolicy::default(),
            Arc::new(ContainedAgentRunner {
                state_dir: daemon.state_dir().to_path_buf(),
            }),
            None,
            DEFAULT_LIMITS,
            Arc::new(MeshPeerLink),
        ))
    }

    fn live(&self, dispatch_id: &str) -> Option<Arc<LiveLane>> {
        self.live.lock().get(dispatch_id).cloned()
    }

    /// Resolves once the dispatch's supervisor and any boot-started return worker have finished with its slot.
    pub async fn settled(&self, dispatch_id: &str) {
        if let Some(live) = self.live(dispatch_id) {
            let _ = live.done.subscribe().wait_for(|done| *done).await;
        }
        let upload = self.uploads.lock().get(dispatch_id).cloned();
        if let Some(upload) = upload {
            let _ = upload.done.subscribe().wait_for(|done| *done).await;
        }
    }
}

/// The signed fields every return of one dispatch shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturnScope {
    pub dispatch_id: String,
    pub lane_id: String,
    pub repo_id: String,
    pub owner_epoch: u64,
    pub dispatch_fence: u64,
    pub base_sha: String,
    pub dispatched_sha: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutReturn {
    pub manifest: v1::BundleManifest,
    pub attestation: v1::LaneReturnAttestation,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LaneReturn {
    Out(Box<OutReturn>),
    NoChange(v1::NoChangeReturnManifest),
}

/// A run changed something when its tree is dirty or its HEAD moved off the dispatched commit.
pub fn changed(status_porcelain: &[u8], head_sha: &str, dispatched_sha: &str) -> bool {
    !status_porcelain.is_empty() || head_sha != dispatched_sha
}

fn artifact_refs(refs: &[v1::Ref]) -> Vec<canon::ArtifactRef<'_>> {
    refs.iter()
        .map(|r| canon::ArtifactRef {
            kind: &r.kind,
            id: &r.id,
            revision: r.revision,
            environment_id: &r.environment_id,
        })
        .collect()
}

/// `out ^<dispatched>`: signed manifest plus attestation; the manifest self-verifies through B3's check.
pub fn out_return(
    key: &SigningKey,
    scope: &ReturnScope,
    advertised_ref: &str,
    result_head_sha: &str,
    bundle_sha256: &str,
    test_artifact_refs: &[v1::Ref],
) -> Result<LaneReturn, DaemonError> {
    let mut manifest = v1::BundleManifest {
        dispatch_id: scope.dispatch_id.clone(),
        repo_id: scope.repo_id.clone(),
        expected_prerequisites: vec![scope.dispatched_sha.clone()],
        advertised_ref: advertised_ref.to_owned(),
        expected_tip_sha: result_head_sha.to_owned(),
        bundle_sha256: bundle_sha256.to_owned(),
        owner_epoch: scope.owner_epoch,
        dispatch_fence: scope.dispatch_fence,
        sender_ed25519_sig: Vec::new(),
    };
    bundle::sign_manifest(key, &mut manifest);
    bundle::verify_manifest(key.verifying_key().as_bytes(), &manifest)?;
    let refs = artifact_refs(test_artifact_refs);
    let message = canon::lane_return_attestation(&canon::LaneReturnFields {
        dispatch_id: &scope.dispatch_id,
        lane_id: &scope.lane_id,
        repo_id: &scope.repo_id,
        owner_epoch: scope.owner_epoch,
        dispatch_fence: scope.dispatch_fence,
        base_sha: &scope.base_sha,
        dispatched_sha: &scope.dispatched_sha,
        result_head_sha,
        bundle_sha256,
        test_artifact_refs: &refs,
    });
    let attestation = v1::LaneReturnAttestation {
        dispatch_id: scope.dispatch_id.clone(),
        lane_id: scope.lane_id.clone(),
        repo_id: scope.repo_id.clone(),
        owner_epoch: scope.owner_epoch,
        dispatch_fence: scope.dispatch_fence,
        base_sha: scope.base_sha.clone(),
        dispatched_sha: scope.dispatched_sha.clone(),
        result_head_sha: result_head_sha.to_owned(),
        bundle_sha256: bundle_sha256.to_owned(),
        test_artifact_refs: test_artifact_refs.to_vec(),
        sender_ed25519_sig: canon::sign(key, &message).to_vec(),
    };
    Ok(LaneReturn::Out(Box::new(OutReturn {
        manifest,
        attestation,
    })))
}

pub fn no_change_return(
    key: &SigningKey,
    scope: &ReturnScope,
    clean_tree_digest: &str,
    test_artifact_refs: &[v1::Ref],
) -> LaneReturn {
    let refs = artifact_refs(test_artifact_refs);
    let message = canon::no_change_return(&canon::NoChangeReturnFields {
        dispatch_id: &scope.dispatch_id,
        lane_id: &scope.lane_id,
        repo_id: &scope.repo_id,
        dispatched_sha: &scope.dispatched_sha,
        clean_tree_digest,
        test_artifact_refs: &refs,
        owner_epoch: scope.owner_epoch,
        dispatch_fence: scope.dispatch_fence,
    });
    LaneReturn::NoChange(v1::NoChangeReturnManifest {
        dispatch_id: scope.dispatch_id.clone(),
        lane_id: scope.lane_id.clone(),
        repo_id: scope.repo_id.clone(),
        dispatched_sha: scope.dispatched_sha.clone(),
        clean_tree_digest: clean_tree_digest.to_owned(),
        test_artifact_refs: test_artifact_refs.to_vec(),
        owner_epoch: scope.owner_epoch,
        dispatch_fence: scope.dispatch_fence,
        sender_ed25519_sig: canon::sign(key, &message).to_vec(),
    })
}

/// Only an exit proof may back a `CancelAck`: an `exited` row with `exited_at`, or a launch that never happened.
pub fn cancel_ack(
    dispatch_id: &str,
    dispatch_fence: u64,
    owner_epoch: u64,
    proof: &ExitProof,
    exit_code: Option<i32>,
) -> Result<v1::PeerPayload, DaemonError> {
    let acked_at_ms = match proof {
        ExitProof::Run(identity) => match (identity.state, identity.exited_at_ms) {
            (ProcState::Exited, Some(at)) => at,
            _ => return Err(refused("CancelAck needs the lane's exit proof")),
        },
        ExitProof::NeverLaunched { at_ms } => *at_ms,
    };
    let acked_at = canon::timestamp_from_ms(u64::try_from(acked_at_ms).unwrap_or(0))
        .map_err(|error| refused(error.to_string()))?;
    Ok(v1::PeerPayload {
        kind: Some(v1::peer_payload::Kind::CancelAck(v1::CancelAck {
            dispatch_id: dispatch_id.to_owned(),
            dispatch_fence,
            exit_proven: true,
            exit_code,
            acked_at: Some(acked_at),
            owner_epoch,
        })),
    })
}

/// A settled lane's immutable exit notice: its `CancelAck`, `acked_at` the latest of the lane's and its commands' exits.
fn exit_notice(
    dispatch_id: &str,
    dispatch_fence: u64,
    owner_epoch: u64,
    proof: &ExitProof,
    exit_code: Option<i32>,
    commands_exited_at: Option<i64>,
) -> Result<v1::PeerPayload, DaemonError> {
    let mut payload = cancel_ack(dispatch_id, dispatch_fence, owner_epoch, proof, exit_code)?;
    if let (Some(latest), Some(v1::peer_payload::Kind::CancelAck(ack))) =
        (commands_exited_at, payload.kind.as_mut())
    {
        let lane = ack
            .acked_at
            .as_ref()
            .and_then(|at| canon::timestamp_ms(at).ok())
            .unwrap_or(0);
        let latest = u64::try_from(latest).unwrap_or(0);
        if latest > lane {
            ack.acked_at =
                Some(canon::timestamp_from_ms(latest).map_err(|error| refused(error.to_string()))?);
        }
    }
    Ok(payload)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaneState {
    Starting,
    Launching,
    Running,
    Stopping,
    CancelRequested,
    Returning,
    Returned,
    NoChange,
    Cancelled,
    Expired,
    Failed,
}

impl LaneState {
    const ALL: [LaneState; 11] = [
        Self::Starting,
        Self::Launching,
        Self::Running,
        Self::Stopping,
        Self::CancelRequested,
        Self::Returning,
        Self::Returned,
        Self::NoChange,
        Self::Cancelled,
        Self::Expired,
        Self::Failed,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Launching => "launching",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::CancelRequested => "cancel_requested",
            Self::Returning => "returning",
            Self::Returned => "returned",
            Self::NoChange => "no_change",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
            Self::Failed => "failed",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == raw)
    }

    fn is_active(self) -> bool {
        matches!(
            self,
            Self::Starting
                | Self::Launching
                | Self::Running
                | Self::Stopping
                | Self::CancelRequested
                | Self::Returning
        )
    }
}

const ACTIVE_SQL: &str =
    "('starting', 'launching', 'running', 'stopping', 'cancel_requested', 'returning')";

#[derive(Debug, Clone)]
struct LaneRow {
    origin: String,
    state: LaneState,
    owner_epoch: u64,
    fence: u64,
    identity: Option<ProcIdentity>,
    exit_code: Option<i32>,
}

fn load(sql: &Connection, dispatch_id: &str) -> Result<Option<LaneRow>, Status> {
    sql.query_row(
        "SELECT origin_env_id, state, owner_epoch, dispatch_fence, sandbox_cgroup_path, sandbox_shim_pid,
                sandbox_start_identity, sandbox_boot_id, sandbox_proc_state, sandbox_exited_at_ms, exit_code
         FROM dispatch_worktrees WHERE dispatch_id = ?1",
        params![dispatch_id],
        |r| {
            let cgroup: Option<String> = r.get(4)?;
            let proc_state: Option<String> = r.get(8)?;
            let identity = match (cgroup, proc_state.as_deref().and_then(ProcState::parse)) {
                (Some(cgroup), Some(state)) => Some(ProcIdentity {
                    cgroup_path: cgroup.into(),
                    shim_pid: r.get(5)?,
                    start_identity: r.get(6)?,
                    boot_id: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                    state,
                    exited_at_ms: r.get(9)?,
                }),
                _ => None,
            };
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                identity,
                r.get::<_, Option<i32>>(10)?,
            ))
        },
    )
    .optional()
    .map_err(internal)?
    .map(|(origin, state, epoch, fence, identity, exit_code)| {
        Ok(LaneRow {
            origin,
            state: LaneState::parse(&state)
                .ok_or_else(|| internal(format!("unknown peer lane state {state}")))?,
            owner_epoch: sql_u64(epoch).map_err(internal)?,
            fence: sql_u64(fence).map_err(internal)?,
            identity,
            exit_code,
        })
    })
    .transpose()
}

pub(crate) fn live_pin(sql: &Connection, env_id: &str) -> Result<(), Status> {
    let revoked: Option<i64> = sql
        .query_row(
            "SELECT revoked FROM mesh_peer_pins WHERE env_id = ?1",
            params![env_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(internal)?;
    match revoked {
        Some(0) => Ok(()),
        _ => Err(denied(format!("{env_id} has no live pin on this host"))),
    }
}

/// S3 `DispatchOrigin` through [`current_fence`]: the caller is the origin and holds a live pin; returns `(epoch, fence)`.
fn prove_origin(sql: &Connection, dispatch_id: &str, caller: &str) -> Result<(u64, u64), Status> {
    let (origin, epoch, fence) = current_fence(sql, dispatch_id)
        .map_err(internal)?
        .ok_or_else(|| Status::not_found("unknown dispatch"))?;
    if origin != caller {
        return Err(denied("caller is not this dispatch's origin"));
    }
    live_pin(sql, caller)?;
    Ok((epoch, fence))
}

async fn write<R: Send + 'static>(
    daemon: &AkortDaemon,
    decide: impl FnOnce(&Connection, i64) -> Result<R, Status> + Send + 'static,
) -> Result<R, Status> {
    let refusal = Arc::new(Mutex::new(None::<Status>));
    let kept = refusal.clone();
    let decided = daemon
        .host(move |tx| {
            let cursor = i64::try_from(tx.next_cursor).unwrap_or(i64::MAX);
            // A refused decision rolls back every statement it ran; the caller still sees its Status.
            decide(tx.sql(), cursor).map_err(|status| {
                *kept.lock() = Some(status);
                crate::error::issue(v1::IssueCode::Unsupported)
            })
        })
        .await?;
    if let Some(lanes) = daemon.mesh().peer_lanes() {
        lanes.bump();
    }
    decided.map_err(|rejection| {
        refusal
            .lock()
            .take()
            .unwrap_or_else(|| crate::error::issue_status(rejection))
    })
}

fn set_state(
    sql: &Connection,
    dispatch_id: &str,
    from: &[LaneState],
    to: LaneState,
) -> Result<bool, Status> {
    let placeholders = vec!["?"; from.len()].join(", ");
    let values = [dispatch_id, to.as_str()]
        .into_iter()
        .chain(from.iter().map(|state| state.as_str()));
    let moved = sql
        .execute(
            &format!(
                "UPDATE dispatch_worktrees SET state = ?2 WHERE dispatch_id = ?1 AND state IN ({placeholders})"
            ),
            rusqlite::params_from_iter(values),
        )
        .map_err(internal)?;
    Ok(moved == 1)
}

/// The lane run's `ProcIdentity` in `dispatch_worktrees.sandbox_*`; live records need `launching` at the fence.
struct LaneLedger {
    daemon: Arc<AkortDaemon>,
    dispatch_id: String,
    fence: u64,
    live: Option<Arc<LiveLane>>,
    last: Mutex<Option<ProcIdentity>>,
    #[cfg(test)]
    hold: Option<RecordHold>,
}

impl LaneLedger {
    fn new(
        daemon: &Arc<AkortDaemon>,
        dispatch_id: &str,
        fence: u64,
        live: Option<Arc<LiveLane>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            daemon: daemon.clone(),
            dispatch_id: dispatch_id.to_owned(),
            fence,
            live,
            last: Mutex::new(None),
            #[cfg(test)]
            hold: daemon
                .mesh()
                .peer_lanes()
                .and_then(|lanes| lanes.record_hold.lock().clone()),
        })
    }

    #[cfg(test)]
    async fn park(&self, state: ProcState, after: bool) {
        if let Some(hold) = self
            .hold
            .as_ref()
            .filter(|hold| hold.state == state && hold.after == after)
        {
            hold.hold.hold().await;
        }
    }

    #[cfg(not(test))]
    async fn park(&self, _state: ProcState, _after: bool) {}

    /// Writes `identity`; `Ok(None)` when a live record no longer matches (for `running`, also the lease), else the lease.
    async fn persist(&self, identity: &ProcIdentity) -> Result<Option<i64>, DaemonError> {
        let (id, fence) = (self.dispatch_id.clone(), sql_i64(self.fence)?);
        let row = (
            identity.cgroup_path.to_string_lossy().into_owned(),
            identity.shim_pid,
            identity.start_identity.clone(),
            identity.boot_id.clone(),
            identity.state.as_str(),
            identity.exited_at_ms,
        );
        let state = identity.state;
        let clock = self.daemon.mesh().clock().clone();
        self.park(state, false).await;
        let lease = write(&self.daemon, move |sql, _| {
            let conditional = state != ProcState::Exited;
            let wnow = (state == ProcState::Running).then(|| clock.now_ms());
            let updated = sql
                .execute(
                    "UPDATE dispatch_worktrees SET sandbox_cgroup_path = ?2, sandbox_shim_pid = ?3,
                       sandbox_start_identity = ?4, sandbox_boot_id = ?5, sandbox_proc_state = ?6,
                       sandbox_exited_at_ms = ?7
                     WHERE dispatch_id = ?1
                       AND (?8 = 0 OR (state = 'launching' AND dispatch_fence = ?9
                                       AND (?10 IS NULL OR lease_expires_at > ?10)))",
                    params![
                        id,
                        row.0,
                        row.1,
                        row.2,
                        row.3,
                        row.4,
                        row.5,
                        conditional,
                        fence,
                        wnow
                    ],
                )
                .map_err(internal)?;
            if updated != 1 {
                return Ok(None);
            }
            sql.query_row(
                "SELECT lease_expires_at FROM dispatch_worktrees WHERE dispatch_id = ?1",
                params![id],
                |r| r.get(0),
            )
            .map(Some)
            .map_err(internal)
        })
        .await
        .map_err(|status| DaemonError::Containment(status.message().to_owned()))?;
        if lease.is_some() {
            *self.last.lock() = Some(identity.clone());
        }
        self.park(state, true).await;
        Ok(lease)
    }

    fn closed(&self) -> DaemonError {
        DaemonError::Containment(format!(
            "lane {} left launching at fence {} (or its lease lapsed); its run may not proceed",
            self.dispatch_id, self.fence
        ))
    }
}

impl ProcLedger for LaneLedger {
    fn record<'a>(&'a self, identity: &'a ProcIdentity) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            match self.persist(identity).await? {
                Some(_) => Ok(()),
                None => Err(self.closed()),
            }
        })
    }

    /// G3, then the conditional `running` record (`launching`, fence, live lease); the permit keeps G3 until the byte.
    fn release_gate<'a>(
        &'a self,
        running: &'a ProcIdentity,
    ) -> Io<'a, Result<GatePermit, DaemonError>> {
        Box::pin(async move {
            let gate = dispatch_gate(&self.daemon, &self.dispatch_id)
                .map_err(|status| DaemonError::Containment(status.message().to_owned()))?;
            let guard = gate.lock_owned().await;
            let lease = self.persist(running).await?.ok_or_else(|| self.closed())?;
            let written = Arc::new(AtomicBool::new(false));
            if let Some(live) = &self.live {
                *live.written.lock() = Some(written.clone());
            }
            Ok(GatePermit {
                guard: Some(guard),
                lease_until_ms: Some(lease),
                written,
            })
        })
    }
}

fn receipt(meta: Option<&v1::CommandMeta>) -> v1::Receipt {
    v1::Receipt {
        client_request_id: meta
            .map(|m| m.client_request_id.clone())
            .unwrap_or_default(),
        target: meta.and_then(|m| m.target.clone()),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        ..Default::default()
    }
}

fn caller(ctx: &ConnCtx) -> Result<String, Status> {
    ctx.mesh_peer
        .as_ref()
        .map(|peer| peer.env_id.clone())
        .ok_or_else(|| denied("peer lane RPCs need an authenticated mesh peer"))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn lease_ms(ts: Option<&prost_types::Timestamp>, now_ms: i64) -> Result<i64, Status> {
    let at = ts
        .ok_or_else(|| Status::invalid_argument("lease_expires_at is required"))
        .and_then(|ts| {
            canon::timestamp_ms(ts).map_err(|e| Status::invalid_argument(e.to_string()))
        })?;
    let at = i64::try_from(at).map_err(|_| Status::invalid_argument("lease is out of range"))?;
    if at <= now_ms {
        return Err(Status::invalid_argument(
            "lease_expires_at is not in the future",
        ));
    }
    Ok(at)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admitted {
    New,
    Existing,
}

/// §1.2 admit in one writer tx: pin, exact replay, then for a new admission tombstone, staged tuple, lease, policy, pin + insert.
fn admit(
    sql: &Connection,
    wnow: i64,
    origin: &str,
    request: &v1::StartRemoteLaneRequest,
    lease_expires_at_ms: i64,
    policy: &AcceptPolicy,
) -> Result<Admitted, Status> {
    live_pin(sql, origin)?;
    if let Some(row) = load(sql, &request.dispatch_id)? {
        if row.origin != origin {
            return Err(denied("dispatch belongs to another origin"));
        }
        return match row.owner_epoch == request.owner_epoch && row.fence == request.dispatch_fence {
            true => Ok(Admitted::Existing),
            false => Err(denied("stale or finished dispatch")),
        };
    }
    let fence = sql_i64(request.dispatch_fence).map_err(internal)?;
    let tombstoned: bool = sql
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM dispatch_tombstones WHERE dispatch_id = ?1 AND dispatch_fence >= ?2)",
            params![request.dispatch_id, fence],
            |row| row.get(0),
        )
        .map_err(internal)?;
    if tombstoned {
        return Err(denied("dispatch is tombstoned at or past this fence"));
    }
    let staged: bool = sql
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM quarantine_attempts WHERE dispatch_id = ?1 AND attempt_id = ?2
               AND direction = 'peer_receive' AND state = 'staged' AND tip_sha = ?3)",
            params![request.dispatch_id, request.attempt_id, request.tip_sha],
            |row| row.get(0),
        )
        .map_err(internal)?;
    if !staged {
        return Err(Status::failed_precondition(
            "no staged bundle for this dispatch attempt and tip",
        ));
    }
    if lease_expires_at_ms <= wnow {
        return Err(Status::invalid_argument(
            "lease_expires_at is not in the future",
        ));
    }
    let active: u32 = sql
        .query_row(
            &format!("SELECT COUNT(*) FROM dispatch_worktrees WHERE state IN {ACTIVE_SQL}"),
            [],
            |row| row.get(0),
        )
        .map_err(internal)?;
    policy
        .check(origin, &request.trust_profile, active)
        .map_err(|error| denied(error.to_string()))?;
    let key = AttemptKey {
        dispatch_id: request.dispatch_id.clone(),
        attempt_id: request.attempt_id.clone(),
        direction: QuarantineDirection::PeerReceive,
    };
    if request.staging_ref != key.staging_ref() {
        return Err(Status::failed_precondition(
            "the staging ref does not name this dispatch's attempt",
        ));
    }
    // Receive records the signed `in` ref it verified, not the transient staging ref.
    let binding = AttemptBinding {
        origin_env_id: origin.to_owned(),
        repo_id: request.repo_id.clone(),
        owner_epoch: request.owner_epoch,
        dispatch_fence: request.dispatch_fence,
        ref_name: bundle::dispatch_in_ref(&request.dispatch_id),
    };
    if !quarantine::pin_staged_attempt(sql, &key, &binding, wnow).map_err(internal)? {
        return Err(Status::failed_precondition(
            "the staged attempt is bound to another origin, epoch, fence, ref or pin key, or it expired",
        ));
    }
    sql.execute(
        "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id, origin_env_id,
           lease_expires_at, state, last_contact_ms, owner_epoch, dispatch_fence, lane_id, attempt_id, tip_sha)
         VALUES (?1, ?2, ?3, '', ?4, ?5, 'starting', ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            request.dispatch_id,
            request.repo_id,
            request.trust_profile,
            origin,
            lease_expires_at_ms,
            wnow,
            sql_i64(request.owner_epoch).map_err(internal)?,
            fence,
            request.lane_id,
            request.attempt_id,
            request.tip_sha,
        ],
    )
    .map_err(internal)?;
    Ok(Admitted::New)
}

/// `starting → launching`: still `starting` at the fence, no tombstone at or past it, and the origin's live pin
/// is still the key its admitted attempt was staged under (B7).
fn reserve_launch(sql: &Connection, dispatch_id: &str, fence: u64) -> Result<bool, Status> {
    let moved = sql
        .execute(
            "UPDATE dispatch_worktrees AS w SET state = 'launching'
             WHERE w.dispatch_id = ?1 AND w.state = 'starting' AND w.dispatch_fence = ?2
               AND NOT EXISTS (SELECT 1 FROM dispatch_tombstones t
                               WHERE t.dispatch_id = w.dispatch_id AND t.dispatch_fence >= w.dispatch_fence)
               AND EXISTS (SELECT 1 FROM mesh_peer_pins p JOIN quarantine_attempts q
                             ON q.dispatch_id = w.dispatch_id AND q.attempt_id = w.attempt_id
                           WHERE p.env_id = w.origin_env_id AND p.revoked = 0 AND p.ed25519_pub = q.pin_ed25519)",
            params![dispatch_id, sql_i64(fence).map_err(internal)?],
        )
        .map_err(internal)?;
    Ok(moved == 1)
}

/// What `build_return` needs from a lane whose run ended on its own.
/// A `returning` lane whose run and commands are proven exited: everything its finalize and delivery need.
struct ReturnRun {
    daemon: Arc<AkortDaemon>,
    lanes: Arc<PeerLanes>,
    host: Arc<DispatchHost>,
    pool: WorktreePool,
    slot: Slot,
    scope: ReturnScope,
    origin: String,
    identity: ProcIdentity,
    exit_code: Option<i32>,
    commands: Option<i64>,
}

async fn start(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::StartRemoteLaneRequest,
) -> Result<v1::Receipt, Status> {
    let origin = caller(ctx)?;
    let lanes = daemon
        .mesh()
        .peer_lanes()
        .ok_or_else(|| Status::from(DaemonError::Containment(PEER_LANES_DISABLED.into())))?;
    lanes.require_ready()?;
    let command = lanes
        .command
        .clone()
        .ok_or_else(|| Status::from(DaemonError::Containment(NO_LANE_COMMAND.into())))?;
    CgroupRoot::get()?;
    let ids = [
        &request.dispatch_id,
        &request.lane_id,
        &request.repo_id,
        &request.attempt_id,
        &request.trust_profile,
    ];
    if !ids.iter().all(|id| valid_id(id))
        || !is_sha(&request.tip_sha)
        || !request.staging_ref.starts_with("refs/akort/staging/")
        || request.owner_epoch == 0
    {
        return Err(Status::invalid_argument("malformed StartRemoteLane"));
    }
    let lease = lease_ms(
        request.lease_expires_at.as_ref(),
        daemon.mesh().clock().now_ms(),
    )?;
    let host = Arc::new((lanes.host)(daemon)?);
    let meta = request.meta.clone();
    let live = LiveLane::new(lease);
    let (verdict, admitted) = tokio::sync::oneshot::channel();
    let driver = Driver {
        daemon: daemon.clone(),
        lanes,
        host,
        live: live.clone(),
        origin,
        request,
        command,
    };
    let task = tokio::spawn(driver.launch_task(verdict));
    live.tasks.lock().push(task.abort_handle());
    admitted
        .await
        .map_err(|_| Status::unavailable("the lane launch task stopped before admission"))??;
    Ok(receipt(meta.as_ref()))
}

/// How a lane's quiescence is proven at its terminal write.
#[derive(Debug, Clone)]
enum Proof {
    Run(ProcIdentity),
    /// No process identity was ever recorded and the launcher joined.
    NeverLaunched,
}

/// A launch that failed after `reserve_launch`; `bound` is the claim whose run was bound, released after settlement.
struct LaunchFailure {
    status: Status,
    bound: Option<(WorktreePool, Slot)>,
}

impl LaunchFailure {
    fn unbound(status: impl Into<Status>) -> Box<Self> {
        Box::new(Self {
            status: status.into(),
            bound: None,
        })
    }
}

/// The daemon-owned launch task and driver of one admitted dispatch, from `reserve_launch` to its terminal write.
struct Driver {
    daemon: Arc<AkortDaemon>,
    lanes: Arc<PeerLanes>,
    host: Arc<DispatchHost>,
    live: Arc<LiveLane>,
    origin: String,
    request: v1::StartRemoteLaneRequest,
    command: LaneCommand,
}

impl Driver {
    fn id(&self) -> &str {
        &self.request.dispatch_id
    }

    fn fence(&self) -> u64 {
        self.request.dispatch_fence
    }

    /// Admits, answers the Start RPC, then drives the lane whether or not the RPC is still waiting.
    async fn launch_task(self, verdict: tokio::sync::oneshot::Sender<Result<(), Status>>) {
        let clock = self.daemon.mesh().clock().clone();
        let lease = *self.live.lease.borrow();
        let (origin, request, policy) = (
            self.origin.clone(),
            self.request.clone(),
            self.lanes.policy.clone(),
        );
        let admitted = write(&self.daemon, move |sql, _| {
            admit(sql, clock.now_ms(), &origin, &request, lease, &policy)
        })
        .await;
        if !matches!(admitted, Ok(Admitted::New)) {
            let _ = verdict.send(admitted.map(drop));
            return;
        }
        self.lanes
            .live
            .lock()
            .insert(self.id().to_owned(), self.live.clone());
        let _ = verdict.send(Ok(()));
        self.drive().await;
        for handle in self.live.tasks.lock().drain(..) {
            handle.abort();
        }
        finish_live(&self.lanes, self.id(), &self.live);
    }

    async fn drive(&self) {
        #[cfg(any(test, feature = "mesh-test-hooks"))]
        park_at(&self.lanes.reserve_hold, self.id()).await;
        let (id, fence) = (self.id().to_owned(), self.fence());
        match write(&self.daemon, move |sql, _| reserve_launch(sql, &id, fence)).await {
            Ok(true) => {}
            Ok(false) => {
                // Only this task enters the launcher, and it never will: the refused reservation proves NeverLaunched.
                self.live.joined.store(true, Ordering::Release);
                if let Err(status) = settle_terminal(
                    &self.daemon,
                    &self.lanes,
                    self.id(),
                    Proof::NeverLaunched,
                    None,
                    None,
                    Some(
                        "launch refused: the lane was cancelled or the origin's pin changed".into(),
                    ),
                )
                .await
                {
                    tracing::warn!(%status, dispatch = %self.id(), "unlaunched lane left for boot reconcile");
                }
                return;
            }
            Err(status) => {
                tracing::warn!(%status, dispatch = %self.id(), "reserve_launch failed; row left for boot reconcile");
                return;
            }
        }
        #[cfg(any(test, feature = "mesh-test-hooks"))]
        if self
            .daemon
            .mesh()
            .failpoints()
            .hit(Point::PeerLaneAfterExecReserve)
            .await
            .is_err()
        {
            return;
        }
        let ledger = LaneLedger::new(&self.daemon, self.id(), fence, Some(self.live.clone()));
        let launched = launch(
            &self.daemon,
            &self.lanes,
            &self.host,
            &self.request,
            &self.origin,
            self.command.clone(),
            &ledger,
        )
        .await;
        self.live.joined.store(true, Ordering::Release);
        match launched {
            Ok((pool, slot, launched)) => self.supervise(&ledger, pool, slot, launched).await,
            Err(failure) => self.launch_failed(&ledger, failure).await,
        }
    }

    /// `launching → failed` (or the cancel/stop outcome) once B0's exit record or a NeverLaunched proof exists.
    async fn launch_failed(&self, ledger: &LaneLedger, failure: Box<LaunchFailure>) {
        let LaunchFailure { status, bound } = *failure;
        tracing::warn!(%status, dispatch = %self.id(), "peer lane launch failed");
        let last = ledger.last.lock().clone();
        let proof = match last {
            Some(identity) if identity.exited_at_ms.is_some() => Proof::Run(identity),
            Some(_) => {
                tracing::error!(dispatch = %self.id(), "launch failed without an exit proof; row and slot kept for boot");
                return;
            }
            None => Proof::NeverLaunched,
        };
        let settled = settle_terminal(
            &self.daemon,
            &self.lanes,
            self.id(),
            proof.clone(),
            None,
            None,
            Some(status.message().to_owned()),
        )
        .await;
        if let Err(status) = settled {
            tracing::warn!(%status, dispatch = %self.id(), "failed launch left unsettled; slot kept");
            return;
        }
        if let Some((pool, slot)) = bound {
            let freed = match proof {
                Proof::Run(identity) => Freed::Run(identity),
                Proof::NeverLaunched => Freed::NeverLaunched,
            };
            let released = release_slot(
                &self.daemon,
                &self.lanes,
                &self.host.launcher,
                &pool,
                slot,
                freed,
            )
            .await;
            if let Err(error) = released {
                tracing::warn!(%error, dispatch = %self.id(), "failed lane launch kept its slot");
            }
        }
    }

    /// Runs a launched lane to its exit proof, closes admission, drains its commands, then settles or returns.
    async fn supervise(
        &self,
        ledger: &LaneLedger,
        pool: WorktreePool,
        slot: Slot,
        mut launched: Launched,
    ) {
        let (id, fence) = (self.id().to_owned(), self.fence());
        let to_running = {
            let id = id.clone();
            write(&self.daemon, move |sql, _| {
                sql.execute(
                    "UPDATE dispatch_worktrees SET state = 'running'
                     WHERE dispatch_id = ?1 AND state = 'launching' AND dispatch_fence = ?2",
                    params![id, sql_i64(fence).map_err(internal)?],
                )
                .map_err(internal)
            })
            .await
        };
        if let Err(status) = to_running {
            tracing::warn!(%status, dispatch = %id, "launching → running not recorded");
        }
        let seed = id.clone();
        let committed = self
            .daemon
            .query_ledger(move |sql| {
                Ok(sql.query_row(
                    "SELECT lease_expires_at FROM dispatch_worktrees WHERE dispatch_id = ?1",
                    params![seed],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .await;
        match committed {
            Ok(at) => self.live.publish_lease(at),
            Err(status) => {
                tracing::warn!(%status, dispatch = %id, "committed lease unread; timer armed on the watch")
            }
        }
        let timer = tokio::spawn(lease_timer(
            self.daemon.clone(),
            self.lanes.clone(),
            self.live.clone(),
            id.clone(),
            fence,
        ));
        self.live.tasks.lock().push(timer.abort_handle());
        let scope = self.scope();
        tokio::spawn(heartbeat(
            self.daemon.clone(),
            self.lanes.clone(),
            self.origin.clone(),
            scope.clone(),
            *self.live.lease.borrow(),
            0,
            LaneState::Running,
        ));
        let mut kill = self.live.kill.subscribe();
        let killed = tokio::select! {
            exited = launched.cgroup.exited() => match exited {
                Ok(()) => false,
                Err(error) => {
                    tracing::warn!(%error, dispatch = %id, "peer lane cgroup watch failed; killing the run");
                    true
                }
            },
            _ = kill.wait_for(|kill| *kill) => true,
        };
        if killed
            && let Err(error) = self
                .host
                .launcher
                .terminate(&launched.identity, Some(&launched.pidfd))
                .await
        {
            tracing::warn!(%error, dispatch = %id, "peer lane terminate failed; killing its cgroup");
            let _ = launched.cgroup.kill();
        }
        let exit_code = launched.child.wait().await.ok().and_then(|s| s.code());
        if let Err(error) = self
            .host
            .launcher
            .finish(ledger, &mut launched.identity)
            .await
        {
            tracing::error!(%error, dispatch = %id, "peer lane exit unproven; row and slot kept");
            timer.abort();
            return;
        }
        let identity = launched.identity.clone();
        if !killed {
            self.close_admission().await;
        }
        let drained = super::remote_command::drain_attached(
            &self.daemon,
            &self.host.launcher,
            &id,
            self.live.kill.subscribe(),
        )
        .await;
        let commands = match drained {
            Ok(latest) => latest,
            Err(error) => {
                tracing::error!(%error, dispatch = %id, "attached commands unproven; row and slot kept");
                timer.abort();
                return;
            }
        };
        if self.state().await == Some(LaneState::Returning) {
            let run = ReturnRun {
                daemon: self.daemon.clone(),
                lanes: self.lanes.clone(),
                host: self.host.clone(),
                pool,
                slot,
                scope,
                origin: self.origin.clone(),
                identity,
                exit_code,
                commands,
            };
            run.run(None, Some(timer.abort_handle())).await;
            return;
        }
        timer.abort();
        let settled = settle_terminal(
            &self.daemon,
            &self.lanes,
            &id,
            Proof::Run(identity.clone()),
            exit_code,
            commands,
            None,
        )
        .await;
        match settled {
            Ok(_) => {
                let freed = Freed::Run(identity);
                let released = release_slot(
                    &self.daemon,
                    &self.lanes,
                    &self.host.launcher,
                    &pool,
                    slot,
                    freed,
                )
                .await;
                if let Err(error) = released {
                    tracing::warn!(%error, dispatch = %id, "peer lane slot release failed");
                }
            }
            Err(status) => {
                tracing::warn!(%status, dispatch = %id, "peer lane settlement failed; slot kept");
            }
        }
    }

    /// `running → returning` under G3 once the lane cgroup emptied on its own; commands are no longer admitted.
    async fn close_admission(&self) {
        let gate = self.lanes.dispatch_gate(self.id());
        let _held = gate.lock().await;
        let (id, fence) = (self.id().to_owned(), self.fence());
        let closed = write(&self.daemon, move |sql, _| {
            sql.execute(
                "UPDATE dispatch_worktrees SET state = 'returning'
                 WHERE dispatch_id = ?1 AND state = 'running' AND dispatch_fence = ?2",
                params![id, sql_i64(fence).map_err(internal)?],
            )
            .map_err(internal)
        })
        .await;
        if let Err(status) = closed {
            tracing::warn!(%status, dispatch = %self.id(), "running → returning not recorded");
        }
        #[cfg(test)]
        self.live.admission_closed.send_replace(true);
    }

    async fn state(&self) -> Option<LaneState> {
        let id = self.id().to_owned();
        let row = self
            .daemon
            .query_ledger(move |sql| {
                load(sql, &id).map_err(|status| DaemonError::Invalid(status.to_string()))
            })
            .await;
        row.ok().flatten().map(|row| row.state)
    }

    fn scope(&self) -> ReturnScope {
        ReturnScope {
            dispatch_id: self.request.dispatch_id.clone(),
            lane_id: self.request.lane_id.clone(),
            repo_id: self.request.repo_id.clone(),
            owner_epoch: self.request.owner_epoch,
            dispatch_fence: self.request.dispatch_fence,
            base_sha: self.request.tip_sha.clone(),
            dispatched_sha: self.request.tip_sha.clone(),
        }
    }
}

/// One terminal write after a quiescence proof: state, `exit_code`, `failure_detail` and the exit notice in one tx.
async fn settle_terminal(
    daemon: &Arc<AkortDaemon>,
    lanes: &PeerLanes,
    dispatch_id: &str,
    proof: Proof,
    exit_code: Option<i32>,
    commands_exited_at: Option<i64>,
    detail: Option<String>,
) -> Result<LaneState, Status> {
    lanes.settle_point(dispatch_id).await;
    let clock = daemon.mesh().clock().clone();
    let id = dispatch_id.to_owned();
    let joined = lanes
        .live(dispatch_id)
        .is_none_or(|live| live.joined.load(Ordering::Acquire));
    let detail = detail.map(|detail| detail.chars().take(1024).collect::<String>());
    let (state, origin) = write(daemon, move |sql, cursor| {
        let row = load(sql, &id)?.ok_or_else(|| Status::not_found("unknown dispatch"))?;
        if !row.state.is_active() {
            return Ok((row.state, None));
        }
        let proof = match proof {
            Proof::Run(identity) => ExitProof::Run(identity),
            Proof::NeverLaunched if row.identity.is_none() && joined => ExitProof::NeverLaunched {
                at_ms: clock.now_ms(),
            },
            Proof::NeverLaunched => {
                return Err(Status::failed_precondition(
                    "NeverLaunched needs no recorded process identity and a joined launcher",
                ));
            }
        };
        let next = match row.state {
            LaneState::CancelRequested => LaneState::Cancelled,
            LaneState::Stopping => LaneState::Expired,
            _ => LaneState::Failed,
        };
        let notice = exit_notice(
            &id,
            row.fence,
            row.owner_epoch,
            &proof,
            exit_code,
            commands_exited_at,
        )
        .map_err(internal)?;
        let detail = detail.filter(|_| next == LaneState::Failed);
        let moved = sql
            .execute(
                "UPDATE dispatch_worktrees SET state = ?2, exit_code = ?3, failure_detail = ?4
                 WHERE dispatch_id = ?1 AND state = ?5 AND dispatch_fence = ?6",
                params![
                    id,
                    next.as_str(),
                    exit_code,
                    detail,
                    row.state.as_str(),
                    sql_i64(row.fence).map_err(internal)?
                ],
            )
            .map_err(internal)?;
        if moved != 1 {
            return Err(internal("the lane row moved during its settlement"));
        }
        if row.state == LaneState::Starting {
            stamp_no_slot(sql, &id, clock.now_ms())?;
        }
        enqueue_in_tx(
            sql,
            cursor,
            &row.origin,
            &cancel_ack_id(&id, row.fence),
            row.owner_epoch,
            row.fence,
            &notice,
        )?;
        Ok((next, Some(row.origin)))
    })
    .await?;
    lanes.drop_gate(dispatch_id);
    if let Some(origin) = origin {
        let daemon = daemon.clone();
        tokio::spawn(async move { flush(&daemon, Some(origin)).await });
    }
    Ok(state)
}

/// Rows the lease timer may stop and the origin may renew (besides `starting`).
const STOPPABLE: &str =
    "(state IN ('launching', 'running') OR (state = 'returning' AND return_upload IS NULL))";

enum Expiry {
    Stopped,
    /// A committed cancel whose kill signal may have been lost; the lease still stops the lane.
    Cancelled,
    Renewed(i64),
    Over,
}

/// `→ stopping` when the committed lease lapsed by the writer clock; otherwise the committed lease to re-arm on.
fn stop_on_expiry(
    sql: &Connection,
    dispatch_id: &str,
    fence: u64,
    wnow: i64,
) -> Result<Expiry, Status> {
    let fence = sql_i64(fence).map_err(internal)?;
    let stopped = sql
        .execute(
            &format!(
                "UPDATE dispatch_worktrees SET state = 'stopping'
                 WHERE dispatch_id = ?1 AND dispatch_fence = ?2 AND lease_expires_at <= ?3 AND {STOPPABLE}"
            ),
            params![dispatch_id, fence, wnow],
        )
        .map_err(internal)?;
    if stopped == 1 {
        return Ok(Expiry::Stopped);
    }
    let state: Option<String> = sql
        .query_row(
            "SELECT state FROM dispatch_worktrees WHERE dispatch_id = ?1",
            params![dispatch_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(internal)?;
    if state.as_deref() == Some(LaneState::CancelRequested.as_str()) {
        return Ok(Expiry::Cancelled);
    }
    let lease: Option<i64> = sql
        .query_row(
            &format!(
                "SELECT lease_expires_at FROM dispatch_worktrees
                 WHERE dispatch_id = ?1 AND dispatch_fence = ?2 AND {STOPPABLE}"
            ),
            params![dispatch_id, fence],
            |row| row.get(0),
        )
        .optional()
        .map_err(internal)?;
    Ok(match lease {
        Some(at) if at > wnow => Expiry::Renewed(at),
        _ => Expiry::Over,
    })
}

/// The driver's BOOTTIME lease deadline, re-armed from the committed lease, until it stops the lane or is aborted.
async fn lease_timer(
    daemon: Arc<AkortDaemon>,
    lanes: Arc<PeerLanes>,
    live: Arc<LiveLane>,
    dispatch_id: String,
    fence: u64,
) {
    let clock = daemon.mesh().clock().clone();
    let mut lease = live.lease.subscribe();
    loop {
        let until = *lease.borrow_and_update();
        let remaining = u64::try_from(until - clock.now_ms()).unwrap_or(0);
        tokio::select! {
            fired = clock.boottime_deadline(Duration::from_millis(remaining)) => {
                if let Err(error) = fired {
                    tracing::warn!(%error, dispatch = %dispatch_id, "lease timer failed");
                    return;
                }
            }
            changed = lease.changed() => {
                if changed.is_err() {
                    return;
                }
                continue;
            }
        }
        let gate = lanes.dispatch_gate(&dispatch_id);
        let held = gate.lock().await;
        let (id, wclock) = (dispatch_id.clone(), clock.clone());
        let expiry = write(&daemon, move |sql, _| {
            stop_on_expiry(sql, &id, fence, wclock.now_ms())
        })
        .await;
        if let Ok(Expiry::Renewed(at)) = expiry {
            live.publish_lease(at);
        }
        drop(held);
        match expiry {
            Ok(Expiry::Stopped | Expiry::Cancelled) => {
                live.kill();
                return;
            }
            Ok(Expiry::Renewed(_)) => {}
            Ok(Expiry::Over) => return,
            Err(status) => {
                tracing::warn!(%status, dispatch = %dispatch_id, "lease expiry write failed");
                return;
            }
        }
    }
}

/// The `(repo_id, trust_profile)` pool at B5's `LaneLayout::pool_root`.
fn open_pool(
    lanes: &PeerLanes,
    host: &DispatchHost,
    origin: &str,
    repo_id: &str,
    trust_profile: &str,
) -> Result<WorktreePool, DaemonError> {
    let capacity = lanes
        .policy
        .max_concurrent
        .clamp(1, super::worktree_pool::MAX_SLOTS);
    let layout = &host.layout;
    WorktreePool::open(
        &host.sandbox,
        &layout.pool_root(repo_id, trust_profile)?,
        &layout.mirror(origin, repo_id)?,
        &layout.ro_dir(),
        capacity,
    )
}

/// `slot_id` as persisted: `<index>:<claim>`, enough to rebuild the handle after a restart.
fn slot_id(slot: &Slot) -> String {
    format!("{}:{}", slot.index, slot.claim)
}

fn rebuild_slot(pool: &WorktreePool, dispatch_id: &str, slot_id: &str) -> Option<Slot> {
    let (index, claim) = slot_id.split_once(':')?;
    let index: u32 = index.parse().ok()?;
    let path = pool.root.join(format!("pool-{index}"));
    Some(Slot {
        index,
        slot_git: path.join("slot.git"),
        tree: path.join("tree"),
        path,
        dispatch_id: dispatch_id.to_owned(),
        claim: claim.to_owned(),
    })
}

/// Whether peer lanes are installed and boot reconcile has finished.
pub fn lanes_ready(daemon: &AkortDaemon) -> bool {
    daemon
        .mesh()
        .peer_lanes()
        .is_some_and(|lanes| lanes.require_ready().is_ok())
}

/// The dispatch's G3 gate lock, refused while mesh lanes are disabled.
pub fn dispatch_gate(
    daemon: &AkortDaemon,
    dispatch_id: &str,
) -> Result<Arc<tokio::sync::Mutex<()>>, Status> {
    let lanes = daemon
        .mesh()
        .peer_lanes()
        .ok_or_else(|| Status::failed_precondition(lane_process::MESH_LANES_DISABLED))?;
    Ok(lanes.dispatch_gate(dispatch_id))
}

/// Installs the peer-lane host and, on every newly admitted peer session (dialed or accepted), resends
/// the pending outbox. Callers: akortd `--mesh-lanes` and in-process gates.
pub fn install(daemon: &Arc<AkortDaemon>, lanes: Arc<PeerLanes>) -> Result<(), DaemonError> {
    daemon.mesh().install_peer_lanes(lanes)?;
    super::peer_router::on_peer_connected(
        daemon,
        Box::new(|daemon, _env| {
            let daemon = daemon.clone();
            tokio::spawn(async move { flush_outbox(&daemon).await });
        }),
    );
    Ok(())
}

/// What B8 needs to run one Pattern B command inside a running dispatch's own slot.
pub(crate) struct CommandSandbox {
    pub host: DispatchHost,
    pub spec: WorkerSandboxSpec,
    pub limits: RunLimits,
}

/// The live lane's sandbox for `dispatch_id`, refused unless lanes are ready and the dispatch is running.
pub(crate) async fn command_sandbox(
    daemon: &Arc<AkortDaemon>,
    dispatch_id: &str,
) -> Result<CommandSandbox, Status> {
    let lanes = daemon
        .mesh()
        .peer_lanes()
        .ok_or_else(|| Status::failed_precondition(lane_process::MESH_LANES_DISABLED))?;
    lanes.require_ready()?;
    let id = dispatch_id.to_owned();
    let row = daemon
        .query_ledger(move |sql| {
            Ok(sql
                .query_row(
                    "SELECT origin_env_id, repo_id, trust_profile, slot_id, lane_id, state
                     FROM dispatch_worktrees WHERE dispatch_id = ?1",
                    params![id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )
                .optional()?)
        })
        .await?
        .ok_or_else(|| Status::not_found("no such dispatch on this peer"))?;
    let (origin, repo_id, trust_profile, slot_id, lane_id, state) = row;
    if state != LaneState::Running.as_str() {
        return Err(Status::failed_precondition(
            "the dispatch's lane is not running",
        ));
    }
    let host = (lanes.host)(daemon)?;
    let pool = open_pool(&lanes, &host, &origin, &repo_id, &trust_profile)?;
    let slot = rebuild_slot(&pool, dispatch_id, &slot_id)
        .ok_or_else(|| Status::internal("dispatch has no slot"))?;
    let spec = lane_spec(
        &lanes,
        &pool,
        &slot,
        &LaneLaunch {
            dispatch_id: dispatch_id.to_owned(),
            origin_env_id: origin,
            agent_id: lane_id.unwrap_or_default(),
            worktree_path: slot.tree.clone(),
            trust_profile,
        },
    )?;
    Ok(CommandSandbox {
        host,
        spec,
        limits: lanes.limits,
    })
}

/// The runner's spec for a lane (or a command in it) on `slot`, plus the slot's git dir writable so the lane can
/// commit, and the mirror's objects read-only; finalize reseals the git dir before any daemon-side git.
fn lane_spec(
    lanes: &PeerLanes,
    pool: &WorktreePool,
    slot: &Slot,
    launch: &LaneLaunch,
) -> Result<WorkerSandboxSpec, DaemonError> {
    let mounts = pool.lane_git_mounts(slot);
    let mut spec = mounts.rw.into_iter().fold(
        lanes.runner.launch_spec(launch)?,
        WorkerSandboxSpec::with_allowed_rw_path,
    );
    spec.allowed_ro_paths.extend(mounts.ro);
    Ok(spec)
}

/// Slot, launch spec, `bind_run`, then B0 under the bound run id; a failure before the bind frees the claim here.
async fn launch(
    daemon: &Arc<AkortDaemon>,
    lanes: &PeerLanes,
    host: &DispatchHost,
    request: &v1::StartRemoteLaneRequest,
    origin: &str,
    command: LaneCommand,
    ledger: &Arc<LaneLedger>,
) -> Result<(WorktreePool, Slot, Launched), Box<LaunchFailure>> {
    let pool = open_pool(
        lanes,
        host,
        origin,
        &request.repo_id,
        &request.trust_profile,
    )
    .map_err(LaunchFailure::unbound)?;
    let slot = pool
        .acquire(&request.dispatch_id, &request.tip_sha)
        .await
        .map_err(LaunchFailure::unbound)?;
    let (id, persisted) = (request.dispatch_id.clone(), slot_id(&slot));
    let prepared = async {
        write(daemon, move |sql, _| {
            sql.execute(
                "UPDATE dispatch_worktrees SET slot_id = ?2 WHERE dispatch_id = ?1",
                params![id, persisted],
            )
            .map_err(internal)
        })
        .await?;
        Ok::<_, Status>(lane_spec(
            lanes,
            &pool,
            &slot,
            &LaneLaunch {
                dispatch_id: request.dispatch_id.clone(),
                origin_env_id: origin.to_owned(),
                agent_id: request.lane_id.clone(),
                worktree_path: slot.tree.clone(),
                trust_profile: request.trust_profile.clone(),
            },
        )?)
    }
    .await;
    let spec = match prepared {
        Ok(spec) => spec,
        Err(status) => {
            if let Err(release) = pool.release_unbound(slot).await {
                tracing::warn!(%release, "unlaunched lane kept its slot");
            }
            return Err(LaunchFailure::unbound(status));
        }
    };
    let run_id = pool.bind_run(&slot).await.map_err(LaunchFailure::unbound)?;
    let spawn = lane_process::contained(
        ContainmentPolicy::new(),
        spec,
        command.program,
        command.args,
        SpawnIo {
            stdin: Stdio::null(),
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        },
    );
    match host
        .launcher
        .launch(ledger.as_ref(), &run_id, &lanes.limits, spawn)
        .await
    {
        Ok(launched) => Ok((pool, slot, launched)),
        Err(error) => Err(Box::new(LaunchFailure {
            status: error.into(),
            bound: Some((pool, slot)),
        })),
    }
}

fn finish_live(lanes: &PeerLanes, dispatch_id: &str, live: &Arc<LiveLane>) {
    let mut map = lanes.live.lock();
    if map.get(dispatch_id).is_some_and(|l| Arc::ptr_eq(l, live)) {
        map.remove(dispatch_id);
    }
    drop(map);
    live.done.send_replace(true);
}

/// What `finalize_return` left: a committed upload to deliver, or a terminal settlement with its notice.
enum Finalized {
    Committed(Box<ReturnUpload>),
    Settled,
}

/// The slot's return before its commit: a signed upload, or the diagnostic of a refused dirty tree.
enum Built {
    Upload(Box<ReturnUpload>),
    Dirty(String),
}

/// How a delivery ended: the origin's explicit decision is recorded, or a cancel or a moved row stopped it.
enum Delivered {
    Decided,
    Stopped,
}

/// How a terminal lane's slot claim is freed.
#[derive(Clone)]
enum Freed {
    Run(ProcIdentity),
    /// Nothing was exec'd: the claim is unbound, or bound but never spawned (`release_stranded`).
    NeverLaunched,
}

impl ReturnRun {
    fn id(&self) -> &str {
        &self.scope.dispatch_id
    }

    /// Finalizes the return unless `persisted` is the committed one, delivers it until the origin decides or a cancel
    /// stops it, then frees the slot. The lease `timer` stays armed until the upload commits.
    async fn run(self, persisted: Option<ReturnUpload>, timer: Option<tokio::task::AbortHandle>) {
        let id = self.id().to_owned();
        let upload = self.lanes.upload(&id);
        let guard = upload.guard.clone().lock_owned().await;
        let finalized = match persisted {
            Some(committed) => Ok(Finalized::Committed(Box::new(committed))),
            None => self.finalize_return().await,
        };
        if let Some(timer) = timer {
            timer.abort();
        }
        let ended = match finalized {
            Ok(Finalized::Committed(committed)) => {
                match self.deliver(*committed, upload.cancel.subscribe()).await {
                    Ok(Delivered::Decided) => Ok(()),
                    Ok(Delivered::Stopped) => self.settle(None).await,
                    Err(status) => Err(status),
                }
            }
            Ok(Finalized::Settled) => Ok(()),
            Err(status) => Err(status),
        };
        drop(guard);
        match ended {
            Ok(()) => {
                let freed = Freed::Run(self.identity.clone());
                let released = release_slot(
                    &self.daemon,
                    &self.lanes,
                    &self.host.launcher,
                    &self.pool,
                    self.slot.clone(),
                    freed,
                )
                .await;
                if let Err(error) = released {
                    tracing::warn!(%error, dispatch = %id, "returned lane kept its slot");
                }
            }
            Err(status) => {
                tracing::error!(%status, dispatch = %id, "return left unsettled; row and slot kept for boot");
            }
        }
        self.lanes.end_upload(&id);
    }

    /// The terminal write for this proven-exited lane; a row already terminal is left as is.
    async fn settle(&self, detail: Option<String>) -> Result<(), Status> {
        settle_terminal(
            &self.daemon,
            &self.lanes,
            self.id(),
            Proof::Run(self.identity.clone()),
            self.exit_code,
            self.commands,
            detail,
        )
        .await
        .map(drop)
    }

    /// Builds the return from the slot and commits it with the §1.2 writer predicate; a dirty tree, an unbuildable
    /// return, a lapsed lease or a cancel settles the lane instead.
    async fn finalize_return(&self) -> Result<Finalized, Status> {
        #[cfg(test)]
        self.lanes.finalize_point(FinalizeAt::Start).await;
        let keys = self
            .daemon
            .mesh()
            .host_keys()
            .ok_or_else(|| Status::unavailable("host keys are not installed"))?;
        let upload = match self.build_return(&keys.ed25519).await {
            Ok(Built::Upload(upload)) => upload,
            Ok(Built::Dirty(detail)) => {
                self.settle(Some(detail)).await?;
                return Ok(Finalized::Settled);
            }
            Err(status) => {
                let detail = format!("the return could not be finalized: {}", status.message());
                self.settle(Some(capped(detail))).await?;
                return Ok(Finalized::Settled);
            }
        };
        #[cfg(test)]
        self.lanes.finalize_point(FinalizeAt::BeforeCommit).await;
        if self.commit_return(&upload).await? {
            return Ok(Finalized::Committed(upload));
        }
        self.settle(None).await?;
        Ok(Finalized::Settled)
    }

    /// Commits `return_upload` under G3 while the lane is `returning` at its fence with a live lease; otherwise takes
    /// the lapsed lease to `stopping` in the same tx and answers `false`.
    async fn commit_return(&self, upload: &ReturnUpload) -> Result<bool, Status> {
        use prost::Message;
        let chunk = v1::BundleChunk {
            dispatch_id: upload.dispatch_id.clone(),
            metadata: Some(upload.metadata.clone()),
            ..Default::default()
        };
        let (id, fence, bytes) = (
            self.id().to_owned(),
            self.scope.dispatch_fence,
            chunk.encode_to_vec(),
        );
        let clock = self.daemon.mesh().clock().clone();
        let gate = self.lanes.dispatch_gate(&id);
        let _held = gate.lock().await;
        write(&self.daemon, move |sql, _| {
            let wnow = clock.now_ms();
            let committed = sql
                .execute(
                    "UPDATE dispatch_worktrees SET return_upload = ?3
                     WHERE dispatch_id = ?1 AND state = 'returning' AND dispatch_fence = ?2
                       AND return_upload IS NULL AND lease_expires_at > ?4",
                    params![id, sql_i64(fence).map_err(internal)?, bytes, wnow],
                )
                .map_err(internal)?;
            if committed == 1 {
                return Ok(true);
            }
            match stop_on_expiry(sql, &id, fence, wnow)? {
                Expiry::Stopped | Expiry::Cancelled | Expiry::Over => Ok(false),
                Expiry::Renewed(_) => Err(internal(
                    "a returning row with a live lease refused its upload",
                )),
            }
        })
        .await
    }

    /// Sends the committed return until the origin answers `Ok`; every `Err`, and an upload past its deadline, stays
    /// pending. Only `Ok{accepted:false}` fails the lane.
    async fn deliver(
        &self,
        upload: ReturnUpload,
        mut cancel: watch::Receiver<bool>,
    ) -> Result<Delivered, Status> {
        let clock = self.daemon.mesh().clock().clone();
        loop {
            if *cancel.borrow_and_update() || !self.still_returning().await? {
                return Ok(Delivered::Stopped);
            }
            let attempt = self
                .lanes
                .link
                .return_lane(&self.daemon, &self.origin, upload.clone());
            let deadline = clock.boottime_deadline(UPLOAD_DEADLINE);
            let answer = tokio::select! {
                answer = attempt => Some(answer),
                _ = deadline => None,
                _ = cancel.wait_for(|cancelled| *cancelled) => return Ok(Delivered::Stopped),
            };
            match answer {
                Some(Ok(receipt)) => {
                    let refused = (!receipt.accepted).then(|| {
                        capped(format!(
                            "the origin refused the return: {:?}",
                            receipt.issue
                        ))
                    });
                    return Ok(match self.record_decision(&upload, refused).await? {
                        true => Delivered::Decided,
                        false => Delivered::Stopped,
                    });
                }
                Some(Err(status)) => {
                    tracing::debug!(%status, dispatch = %self.id(), "return stays pending");
                }
                None => {
                    tracing::debug!(dispatch = %self.id(), "return upload passed its deadline; stays pending");
                }
            }
            let backoff = clock.boottime_deadline(RETURN_BACKOFF);
            #[cfg(test)]
            self.lanes
                .pending_returns
                .send_modify(|attempts| *attempts += 1);
            tokio::select! {
                _ = backoff => {}
                _ = cancel.wait_for(|cancelled| *cancelled) => return Ok(Delivered::Stopped),
            }
        }
    }

    async fn still_returning(&self) -> Result<bool, Status> {
        let (id, fence) = (self.id().to_owned(), self.scope.dispatch_fence);
        let row = self
            .daemon
            .query_ledger(move |sql| {
                load(sql, &id).map_err(|status| DaemonError::Invalid(status.to_string()))
            })
            .await?;
        Ok(row.is_some_and(|row| row.state == LaneState::Returning && row.fence == fence))
    }

    /// The origin's explicit decision: `returned`/`no_change`, or `failed` on a refusal receipt; `false` if the row moved.
    async fn record_decision(
        &self,
        upload: &ReturnUpload,
        refused: Option<String>,
    ) -> Result<bool, Status> {
        let next = match (&refused, &upload.metadata) {
            (Some(_), _) => LaneState::Failed,
            (None, v1::bundle_chunk::Metadata::NoChangeReturn(_)) => LaneState::NoChange,
            (None, _) => LaneState::Returned,
        };
        let (id, fence) = (self.id().to_owned(), self.scope.dispatch_fence);
        let moved = write(&self.daemon, move |sql, _| {
            sql.execute(
                "UPDATE dispatch_worktrees SET state = ?2, failure_detail = ?3
                 WHERE dispatch_id = ?1 AND state = 'returning' AND dispatch_fence = ?4",
                params![
                    id,
                    next.as_str(),
                    refused,
                    sql_i64(fence).map_err(internal)?
                ],
            )
            .map_err(internal)
        })
        .await?;
        if moved == 1 {
            self.lanes.drop_gate(self.id());
        }
        Ok(moved == 1)
    }

    async fn build_return(&self, key: &SigningKey) -> Result<Built, Status> {
        let scope = &self.scope;
        self.pool.reseal(&self.slot)?;
        let git = self.pool.git(&self.slot);
        let stdout =
            |out: super::git::GitOutput| String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let status = self.pool.status(&self.slot).await?;
        if !status.is_empty() {
            return Ok(Built::Dirty(dirty_detail(&status)));
        }
        let head = stdout(
            git.run(&["rev-parse", "--verify", "HEAD"])
                .await?
                .ok("rev-parse")?,
        );
        if head == scope.dispatched_sha {
            let tree_ref = format!("{}^{{tree}}", scope.dispatched_sha);
            let tree = stdout(
                git.run(&["rev-parse", &tree_ref])
                    .await?
                    .ok("rev-parse tree")?,
            );
            let LaneReturn::NoChange(manifest) = no_change_return(key, scope, &tree, &[]) else {
                return Err(internal("no-change return builder"));
            };
            return Ok(Built::Upload(Box::new(ReturnUpload {
                dispatch_id: scope.dispatch_id.clone(),
                bundle: None,
                metadata: v1::bundle_chunk::Metadata::NoChangeReturn(manifest),
            })));
        }
        let out_ref = format!("refs/akort/dispatch/{}/out", scope.dispatch_id);
        git.run(&["update-ref", &out_ref, &head])
            .await?
            .ok("update-ref")?;
        let path = durable_bundle(&git, &out_ref, &scope.dispatched_sha, &self.slot.path).await?;
        let digest = hex::encode(bundle::file_sha256(&path)?);
        let LaneReturn::Out(out) = out_return(key, scope, &out_ref, &head, &digest, &[])? else {
            return Err(internal("out return builder"));
        };
        Ok(Built::Upload(Box::new(ReturnUpload {
            dispatch_id: scope.dispatch_id.clone(),
            bundle: Some(path),
            metadata: v1::bundle_chunk::Metadata::ReturnAttestation(out.attestation),
        })))
    }
}

/// `bundle create` into `out.bundle.tmp`, then fsync, rename to `out.bundle` and fsync the directory.
async fn durable_bundle(
    git: &super::git::ContainedGit,
    out_ref: &str,
    base: &str,
    dir: &Path,
) -> Result<PathBuf, Status> {
    let (tmp, path) = (dir.join("out.bundle.tmp"), dir.join("out.bundle"));
    match std::fs::remove_file(&tmp) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(internal(error)),
        _ => {}
    }
    let plan = BundlePlan::Incremental {
        base: base.to_owned(),
    };
    bundle::create_bundle(git, out_ref, &plan, &tmp)
        .await?
        .ok_or_else(|| internal("an incremental return produced no bundle"))?;
    let (renamed, dir) = (path.clone(), dir.to_path_buf());
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        std::fs::File::open(&tmp)?.sync_all()?;
        std::fs::rename(&tmp, &renamed)?;
        std::fs::File::open(&dir)?.sync_all()
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    Ok(path)
}

/// `failure_detail` of a refused dirty slot: its first dirty or untracked paths, capped.
fn dirty_detail(status: &[u8]) -> String {
    let mut records = status.split(|byte| *byte == 0).filter(|r| !r.is_empty());
    let (mut paths, mut total) = (Vec::new(), 0usize);
    while let Some(record) = records.next() {
        let fields = match record.first() {
            Some(b'1') => 9,
            Some(b'2') => 10,
            Some(b'u') => 11,
            Some(b'?' | b'!') => 2,
            _ => continue,
        };
        if record.first() == Some(&b'2') {
            records.next();
        }
        let text = String::from_utf8_lossy(record);
        let Some(path) = text.splitn(fields, ' ').nth(fields - 1) else {
            continue;
        };
        total += 1;
        if paths.len() < MAX_DIRTY_PATHS {
            paths.push(path.to_owned());
        }
    }
    let mut detail = format!(
        "dirty tree refused (never auto-committed): {}",
        paths.join(", ")
    );
    if total > paths.len() {
        detail.push_str(&format!(" (+{} more)", total - paths.len()));
    }
    capped(detail)
}

fn capped(detail: String) -> String {
    if detail.len() <= MAX_FAILURE_DETAIL {
        return detail;
    }
    let mut end = MAX_FAILURE_DETAIL - 3;
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &detail[..end])
}

/// The committed return of a `returning` row; an `out` needs `out.bundle` with the signed `bundle_sha256`.
fn stored_return(bytes: &[u8], slot: &Slot) -> Result<ReturnUpload, String> {
    use prost::Message;
    let chunk = v1::BundleChunk::decode(bytes)
        .map_err(|error| format!("undecodable return_upload: {error}"))?;
    let metadata = chunk
        .metadata
        .ok_or_else(|| "return_upload has no return".to_owned())?;
    let bundle = match &metadata {
        v1::bundle_chunk::Metadata::NoChangeReturn(_) => None,
        v1::bundle_chunk::Metadata::ReturnAttestation(attestation) => {
            let path = slot.path.join("out.bundle");
            match bundle::file_sha256(&path) {
                Ok(digest) if hex::encode(digest) == attestation.bundle_sha256 => Some(path),
                Ok(_) => return Err("out.bundle does not match the signed bundle_sha256".into()),
                Err(error) => return Err(format!("out.bundle is unreadable: {error}")),
            }
        }
        _ => return Err("return_upload has no return".into()),
    };
    Ok(ReturnUpload {
        dispatch_id: chunk.dispatch_id,
        bundle,
        metadata,
    })
}

/// Frees a terminal lane's claim after its finalize and delivery tasks: slot guard, `reap_prefix` of the claim's git
/// cgroups, the release variant, then `slot_released_at_ms`.
async fn release_slot(
    daemon: &Arc<AkortDaemon>,
    lanes: &PeerLanes,
    launcher: &LaneLauncher,
    pool: &WorktreePool,
    slot: Slot,
    freed: Freed,
) -> Result<(), DaemonError> {
    #[cfg(test)]
    lanes.release_point(&slot.dispatch_id).await;
    let upload = lanes.uploads.lock().get(&slot.dispatch_id).cloned();
    let _joined = match &upload {
        Some(upload) => Some(upload.guard.clone().lock_owned().await),
        None => None,
    };
    launcher
        .reap_prefix(WorktreePool::claim_prefix(&slot))
        .await?;
    let id = slot.dispatch_id.clone();
    match freed {
        Freed::Run(identity) => pool.release(slot, &identity).await?,
        Freed::NeverLaunched => match pool.release_unbound(slot.clone()).await {
            Err(_) => pool.release_stranded(slot).await?,
            released => released?,
        },
    }
    stamp_released(daemon, &id).await
}

async fn stamp_released(daemon: &Arc<AkortDaemon>, dispatch_id: &str) -> Result<(), DaemonError> {
    let (id, clock) = (dispatch_id.to_owned(), daemon.mesh().clock().clone());
    write(daemon, move |sql, _| {
        sql.execute(
            "UPDATE dispatch_worktrees SET slot_released_at_ms = ?2
             WHERE dispatch_id = ?1 AND slot_released_at_ms IS NULL",
            params![id, clock.now_ms()],
        )
        .map_err(internal)
    })
    .await
    .map_err(into_daemon)?;
    Ok(())
}

/// Runs off the supervisor so a slow dial never delays the watchdog.
async fn heartbeat(
    daemon: Arc<AkortDaemon>,
    lanes: Arc<PeerLanes>,
    origin: String,
    scope: ReturnScope,
    lease_expires_at_ms: i64,
    seq: u64,
    state: LaneState,
) {
    let now = daemon.mesh().clock().now_ms();
    let to_ts = |ms: i64| canon::timestamp_from_ms(u64::try_from(ms).unwrap_or(0)).ok();
    let payload = v1::PeerPayload {
        kind: Some(v1::peer_payload::Kind::DispatchHeartbeat(
            v1::DispatchHeartbeat {
                dispatch_id: scope.dispatch_id.clone(),
                dispatch_fence: scope.dispatch_fence,
                state: state.as_str().to_owned(),
                lease_expires_at: to_ts(lease_expires_at_ms),
                sent_at: to_ts(now),
                owner_epoch: scope.owner_epoch,
            },
        )),
    };
    let message_id = heartbeat_id(&scope.dispatch_id, scope.dispatch_fence, seq);
    if let Err(status) = send_outbox(&daemon, &lanes, &origin, &message_id, &scope, payload).await {
        tracing::debug!(%status, %message_id, "heartbeat left pending in the outbox");
    }
}

/// Durable before send: the row commits `pending`, then the same delivery path [`flush_outbox`] retries.
async fn send_outbox(
    daemon: &Arc<AkortDaemon>,
    lanes: &Arc<PeerLanes>,
    dest: &str,
    message_id: &str,
    scope: &ReturnScope,
    payload: v1::PeerPayload,
) -> Result<(), Status> {
    enqueue_outbox(daemon, dest, message_id, scope, &payload).await?;
    let Some(claim) = InFlight::claim(lanes, dest, message_id) else {
        return Err(Status::unavailable(
            "the outbox row is already being delivered",
        ));
    };
    deliver_pending(daemon, lanes, &claim).await
}

/// One outbox row's membership in `lanes.flushing`, released when its delivery ends (or its task is dropped).
struct InFlight {
    lanes: Arc<PeerLanes>,
    key: (String, String),
}

impl InFlight {
    fn claim(lanes: &Arc<PeerLanes>, dest: &str, message_id: &str) -> Option<Self> {
        let key = (dest.to_owned(), message_id.to_owned());
        lanes.flushing.lock().insert(key.clone()).then(|| Self {
            lanes: lanes.clone(),
            key,
        })
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.lanes.flushing.lock().remove(&self.key);
    }
}

/// The `pending` row alone; idempotent on `(dest, message_id)`.
async fn enqueue_outbox(
    daemon: &Arc<AkortDaemon>,
    dest: &str,
    message_id: &str,
    scope: &ReturnScope,
    payload: &v1::PeerPayload,
) -> Result<(), Status> {
    let (dest, id, payload) = (dest.to_owned(), message_id.to_owned(), payload.clone());
    let (epoch, fence) = (scope.owner_epoch, scope.dispatch_fence);
    write(daemon, move |sql, cursor| {
        enqueue_in_tx(sql, cursor, &dest, &id, epoch, fence, &payload)
    })
    .await
}

/// Inserts a `pending` outbox row in the caller's transaction; an existing `(dest, message_id)` is kept as is.
fn enqueue_in_tx(
    sql: &Connection,
    cursor: i64,
    dest: &str,
    message_id: &str,
    owner_epoch: u64,
    dispatch_fence: u64,
    payload: &v1::PeerPayload,
) -> Result<(), Status> {
    use prost::Message;
    sql.execute(
        "INSERT OR IGNORE INTO peer_outbox (dest_env_id, message_id, payload, owner_epoch, dispatch_fence, state, created_cursor)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)",
        params![
            dest,
            message_id,
            payload.encode_to_vec(),
            sql_i64(owner_epoch).map_err(internal)?,
            sql_i64(dispatch_fence).map_err(internal)?,
            cursor
        ],
    )
    .map_err(internal)?;
    Ok(())
}

/// Delivers one claimed row's stored payload if it is still `pending`, the send bounded by `PEER_RPC_DEADLINE`;
/// only a receipt marks it `sent`.
async fn deliver_pending(
    daemon: &Arc<AkortDaemon>,
    lanes: &PeerLanes,
    claim: &InFlight,
) -> Result<(), Status> {
    use prost::Message;
    let (dest, message_id) = (claim.key.0.as_str(), claim.key.1.as_str());
    let (key_dest, key_id) = claim.key.clone();
    let stored: Option<Vec<u8>> = daemon
        .query_ledger(move |sql| {
            Ok(sql
                .query_row(
                    "SELECT payload FROM peer_outbox WHERE dest_env_id = ?1 AND message_id = ?2 AND state = 'pending'",
                    params![key_dest, key_id],
                    |row| row.get(0),
                )
                .optional()?)
        })
        .await?;
    let Some(stored) = stored else {
        return Ok(());
    };
    let payload = v1::PeerPayload::decode(stored.as_slice()).map_err(internal)?;
    tokio::time::timeout(
        PEER_RPC_DEADLINE,
        lanes.link.deliver(daemon, dest, message_id, payload),
    )
    .await
    .map_err(|_| Status::deadline_exceeded("peer outbox delivery timed out"))??;
    let (dest, id) = (dest.to_owned(), message_id.to_owned());
    write(daemon, move |sql, _| {
        sql.execute(
            "UPDATE peer_outbox SET state = 'sent' WHERE dest_env_id = ?1 AND message_id = ?2",
            params![dest, id],
        )
        .map_err(internal)
    })
    .await
    .map(|_| ())
}

const FLUSH_BATCH: i64 = 256;

/// The mesh sweep tick's peer-lane step: wakes the origin dispatcher and the staged-attempt GC (neither is
/// awaited), then resends every `pending` `peer_outbox` row; a no-op without `--mesh-lanes`.
pub async fn flush_outbox(daemon: &Arc<AkortDaemon>) {
    super::dispatch::sweep(daemon.environment_id());
    if let Some(lanes) = daemon.mesh().peer_lanes() {
        wake_gc(daemon, &lanes);
        wake_reclaim(daemon, &lanes);
    }
    flush(daemon, None).await;
}

/// Runs staged-attempt GC passes off the tick, one runner at a time, until a pass reports nothing more due.
fn wake_gc(daemon: &Arc<AkortDaemon>, lanes: &Arc<PeerLanes>) {
    if lanes.require_ready().is_err() || lanes.gc_running.swap(true, Ordering::AcqRel) {
        return;
    }
    let (daemon, lanes) = (daemon.clone(), lanes.clone());
    tokio::spawn(async move {
        let _running = GcRunning(lanes.clone());
        loop {
            let pass = match (lanes.host)(&daemon) {
                Ok(host) => {
                    bundle::collect_staged_attempts(&host, daemon.mesh().clock().now_ms()).await
                }
                Err(error) => Err(error),
            };
            lanes.bump();
            match pass {
                Ok(pass) if pass.more => continue,
                Ok(_) => break,
                Err(error) => {
                    tracing::warn!(%error, "staged-attempt GC pass failed");
                    break;
                }
            }
        }
    });
}

struct GcRunning(Arc<PeerLanes>);

impl Drop for GcRunning {
    fn drop(&mut self) {
        self.0.gc_running.store(false, Ordering::Release);
    }
}

/// Resends `pending` rows oldest first, each in its own task; rows already in flight are skipped, never awaited.
async fn flush(daemon: &Arc<AkortDaemon>, only_dest: Option<String>) {
    let Some(lanes) = daemon.mesh().peer_lanes() else {
        return;
    };
    let rows = daemon
        .query_ledger(move |sql| {
            let mut statement = sql.prepare(
                "SELECT dest_env_id, message_id FROM peer_outbox
                 WHERE state = 'pending' AND (?1 IS NULL OR dest_env_id = ?1)
                 ORDER BY created_cursor LIMIT ?2",
            )?;
            let rows = statement
                .query_map(params![only_dest, FLUSH_BATCH], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(status) => {
            tracing::warn!(%status, "peer outbox scan failed");
            return;
        }
    };
    let mut deliveries = tokio::task::JoinSet::new();
    for (dest, message_id) in rows {
        let Some(claim) = InFlight::claim(&lanes, &dest, &message_id) else {
            continue;
        };
        let (daemon, lanes) = (daemon.clone(), lanes.clone());
        deliveries.spawn(async move {
            if let Err(status) = deliver_pending(&daemon, &lanes, &claim).await {
                tracing::debug!(%status, message_id = %claim.key.1, "peer outbox row stays pending");
            }
        });
    }
    while deliveries.join_next().await.is_some() {}
}

async fn renew(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::RenewDispatchLeaseRequest,
) -> Result<v1::Receipt, Status> {
    let origin = caller(ctx)?;
    let lanes = daemon
        .mesh()
        .peer_lanes()
        .ok_or_else(|| Status::from(DaemonError::Containment(PEER_LANES_DISABLED.into())))?;
    lanes.require_ready()?;
    let clock = daemon.mesh().clock().clone();
    let lease = lease_ms(request.lease_expires_at.as_ref(), clock.now_ms())?;
    let (id, fence, caller_env) = (
        request.dispatch_id.clone(),
        request.dispatch_fence,
        origin.clone(),
    );
    let gate = lanes.dispatch_gate(&request.dispatch_id);
    let held = gate.lock().await;
    let committed = write(daemon, move |sql, _| {
        let (_, current) = prove_origin(sql, &id, &caller_env)?;
        if fence != current {
            return Err(denied("stale dispatch fence"));
        }
        let wnow = clock.now_ms();
        let renewed = sql
            .execute(
                &format!(
                    "UPDATE dispatch_worktrees SET lease_expires_at = MAX(lease_expires_at, ?2), last_contact_ms = ?3
                     WHERE dispatch_id = ?1 AND dispatch_fence = ?4 AND lease_expires_at > ?3
                       AND (state = 'starting' OR {STOPPABLE})"
                ),
                params![id, lease, wnow, sql_i64(fence).map_err(internal)?],
            )
            .map_err(internal)?;
        if renewed != 1 {
            return Err(Status::failed_precondition(
                "the lane's lease lapsed or it is no longer renewable",
            ));
        }
        sql.query_row(
            "SELECT lease_expires_at FROM dispatch_worktrees WHERE dispatch_id = ?1",
            params![id],
            |row| row.get::<_, i64>(0),
        )
        .map_err(internal)
    })
    .await;
    if let (Ok(at), Some(live)) = (&committed, lanes.live(&request.dispatch_id)) {
        live.publish_lease(*at);
    }
    drop(held);
    committed?;
    let daemon = daemon.clone();
    tokio::spawn(async move { flush(&daemon, Some(origin)).await });
    Ok(receipt(request.meta.as_ref()))
}

/// What a committed cancel leaves for others to finish.
#[derive(Debug, Clone, PartialEq)]
enum Cancelled {
    /// The live driver kills the lane and settles it with the ack.
    Signalled,
    /// The ack committed with this transaction, or was replayed from the recorded proof.
    Acked(v1::CancelAck),
    /// Nothing was ever admitted here: this origin's tombstone at this fence is the receipt.
    Tombstoned(u64),
}

/// A `starting` lane never acquired a slot (acquire follows `reserve_launch`), so its terminal write frees nothing.
fn stamp_no_slot(sql: &Connection, dispatch_id: &str, wnow: i64) -> Result<(), Status> {
    sql.execute(
        "UPDATE dispatch_worktrees SET slot_released_at_ms = ?2 WHERE dispatch_id = ?1 AND slot_released_at_ms IS NULL",
        params![dispatch_id, wnow],
    )
    .map_err(internal)?;
    Ok(())
}

/// Queues the `CancelAck` for `(dispatch, fence)` in the caller's transaction.
#[allow(clippy::too_many_arguments)]
fn ack_in_tx(
    sql: &Connection,
    cursor: i64,
    dispatch_id: &str,
    dest: &str,
    fence: u64,
    epoch: u64,
    proof: &ExitProof,
    exit_code: Option<i32>,
) -> Result<Cancelled, Status> {
    let payload = cancel_ack(dispatch_id, fence, epoch, proof, exit_code).map_err(internal)?;
    let Some(v1::peer_payload::Kind::CancelAck(ack)) = payload.kind.clone() else {
        return Err(internal("cancel ack builder"));
    };
    enqueue_in_tx(
        sql,
        cursor,
        dest,
        &cancel_ack_id(dispatch_id, fence),
        epoch,
        fence,
        &payload,
    )?;
    Ok(Cancelled::Acked(ack))
}

/// A cancel for a dispatch with no lane row: insert-or-keep the tombstone, never touching another origin's.
fn tombstone(
    sql: &Connection,
    cursor: i64,
    wnow: i64,
    dispatch_id: &str,
    caller: &str,
    fence: u64,
) -> Result<Cancelled, Status> {
    let at = sql_i64(fence).map_err(internal)?;
    sql.execute(
        "INSERT INTO dispatch_tombstones (dispatch_id, origin_env_id, dispatch_fence, reason, tombstoned_at_ms)
         VALUES (?1, ?2, ?3, 'cancel_before_start', ?4) ON CONFLICT(dispatch_id) DO NOTHING",
        params![dispatch_id, caller, at, wnow],
    )
    .map_err(internal)?;
    let owner: String = sql
        .query_row(
            "SELECT origin_env_id FROM dispatch_tombstones WHERE dispatch_id = ?1",
            params![dispatch_id],
            |row| row.get(0),
        )
        .map_err(internal)?;
    if owner != caller {
        return Err(denied("the dispatch is tombstoned by another origin"));
    }
    sql.execute(
        "UPDATE dispatch_tombstones SET dispatch_fence = MAX(dispatch_fence, ?3)
         WHERE dispatch_id = ?1 AND origin_env_id = ?2",
        params![dispatch_id, caller, at],
    )
    .map_err(internal)?;
    let staged: Option<i64> = sql
        .query_row(
            "SELECT owner_epoch FROM quarantine_attempts
             WHERE dispatch_id = ?1 AND direction = 'peer_receive' AND origin_env_id = ?2
               AND dispatch_fence = ?3 AND owner_epoch IS NOT NULL
             ORDER BY attempt_id LIMIT 1",
            params![dispatch_id, caller, at],
            |row| row.get(0),
        )
        .optional()
        .map_err(internal)?;
    match staged {
        Some(epoch) => ack_in_tx(
            sql,
            cursor,
            dispatch_id,
            caller,
            fence,
            sql_u64(epoch).map_err(internal)?,
            &ExitProof::NeverLaunched { at_ms: wnow },
            None,
        ),
        None => Ok(Cancelled::Tombstoned(fence)),
    }
}

/// The cancel decision, under G3: origin and fence checks, then the §1.2 cancel row for the lane's state.
fn cancel_tx(
    sql: &Connection,
    cursor: i64,
    wnow: i64,
    dispatch_id: &str,
    caller: &str,
    fence: u64,
    driven: bool,
) -> Result<Cancelled, Status> {
    live_pin(sql, caller)?;
    let Some(row) = load(sql, dispatch_id)? else {
        return tombstone(sql, cursor, wnow, dispatch_id, caller, fence);
    };
    if row.origin != caller {
        return Err(denied("caller is not this dispatch's origin"));
    }
    if fence < row.fence {
        return Err(denied("stale dispatch fence"));
    }
    let advance = || match advance_fence(sql, dispatch_id, caller, row.owner_epoch, fence) {
        Ok(true) => Ok(()),
        Ok(false) => Err(denied("stale dispatch fence")),
        Err(error) => Err(internal(error)),
    };
    let recorded = match &row.identity {
        Some(identity) if identity.exited_at_ms.is_some() => Some(ExitProof::Run(identity.clone())),
        Some(_) => None,
        None => Some(ExitProof::NeverLaunched { at_ms: wnow }),
    };
    match row.state {
        LaneState::Starting => {
            advance()?;
            set_state(sql, dispatch_id, &[row.state], LaneState::Cancelled)?;
            stamp_no_slot(sql, dispatch_id, wnow)?;
            sql.execute(
                "INSERT INTO dispatch_tombstones (dispatch_id, origin_env_id, dispatch_fence, reason, tombstoned_at_ms)
                 VALUES (?1, ?2, ?3, 'cancelled', ?4)
                 ON CONFLICT(dispatch_id) DO UPDATE SET dispatch_fence = MAX(dispatch_fence, excluded.dispatch_fence)
                 WHERE origin_env_id = excluded.origin_env_id",
                params![dispatch_id, caller, sql_i64(fence).map_err(internal)?, wnow],
            )
            .map_err(internal)?;
            let proof = ExitProof::NeverLaunched { at_ms: wnow };
            ack_in_tx(
                sql,
                cursor,
                dispatch_id,
                caller,
                fence,
                row.owner_epoch,
                &proof,
                None,
            )
        }
        state if state.is_active() && driven => {
            advance()?;
            set_state(sql, dispatch_id, &[state], LaneState::CancelRequested)?;
            Ok(Cancelled::Signalled)
        }
        LaneState::Returning if row.identity.is_some() => {
            let Some(proof) = recorded else {
                return Err(Status::unavailable("the lane's exit is unproven"));
            };
            if super::remote_command::has_unproven(sql, dispatch_id).map_err(internal)? {
                return Err(Status::unavailable(
                    "the lane's attached commands have no exit proof",
                ));
            }
            advance()?;
            set_state(sql, dispatch_id, &[row.state], LaneState::Cancelled)?;
            ack_in_tx(
                sql,
                cursor,
                dispatch_id,
                caller,
                fence,
                row.owner_epoch,
                &proof,
                row.exit_code,
            )
        }
        state if state.is_active() => Err(Status::unavailable(
            "lane exit is unproven; boot reconcile has not settled it",
        )),
        _ => {
            let Some(proof) = recorded else {
                return Err(Status::unavailable("the lane's exit is unproven"));
            };
            ack_in_tx(
                sql,
                cursor,
                dispatch_id,
                caller,
                fence,
                row.owner_epoch,
                &proof,
                row.exit_code,
            )
        }
    }
}

async fn cancel(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    dispatch_id: &str,
    dispatch_fence: u64,
) -> Result<Cancelled, Status> {
    let origin = caller(ctx)?;
    let lanes = daemon
        .mesh()
        .peer_lanes()
        .ok_or_else(|| Status::from(DaemonError::Containment(PEER_LANES_DISABLED.into())))?;
    lanes.require_ready()?;
    // Daemon-owned: a dropped Cancel RPC never loses the post-commit kill and upload-cancel signals.
    tokio::spawn(commit_cancel(
        daemon.clone(),
        lanes,
        origin,
        dispatch_id.to_owned(),
        dispatch_fence,
    ))
    .await
    .map_err(internal)?
}

async fn commit_cancel(
    daemon: Arc<AkortDaemon>,
    lanes: Arc<PeerLanes>,
    origin: String,
    dispatch_id: String,
    dispatch_fence: u64,
) -> Result<Cancelled, Status> {
    let (daemon, dispatch_id) = (&daemon, dispatch_id.as_str());
    let gate = lanes.dispatch_gate(dispatch_id);
    let held = gate.lock().await;
    let live = lanes.live(dispatch_id);
    let clock = daemon.mesh().clock().clone();
    let (id, caller_env, driven) = (dispatch_id.to_owned(), origin.clone(), live.is_some());
    let decided = write(daemon, move |sql, cursor| {
        cancel_tx(
            sql,
            cursor,
            clock.now_ms(),
            &id,
            &caller_env,
            dispatch_fence,
            driven,
        )
    })
    .await;
    drop(held);
    let decided = decided?;
    #[cfg(test)]
    lanes.cancel_point().await;
    lanes.cancel_upload(dispatch_id);
    match (&decided, live) {
        (Cancelled::Signalled, Some(live)) => live.kill(),
        (Cancelled::Signalled, None) => {}
        (Cancelled::Acked(_) | Cancelled::Tombstoned(_), _) => lanes.drop_gate(dispatch_id),
    }
    let daemon = daemon.clone();
    tokio::spawn(async move { flush(&daemon, Some(origin)).await });
    Ok(decided)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub settled: Vec<String>,
    /// Rows whose exit could not be proven; they stay active and keep their slots.
    pub unproven: Vec<String>,
}

/// Settles every unfinished peer lane before Start, Renew and Cancel are served; until it returns they refuse
/// with UNAVAILABLE. A recorded run is killed and proven exited (`launcher.recover`), its slot is released against
/// that proof (or `release_unbound` when nothing was bound), `cancel_requested` rows end `cancelled` with their
/// `CancelAck` queued for [`flush_outbox`], and every other interrupted row ends `failed`.
/// akortd runs it only on the `--mesh-lanes` path: a daemon restarted without the flag leaves these rows
/// untouched (no lazy partial action), and the next start with it reconciles them. In-process gates call it
/// explicitly after `install_peer_lanes`.
pub async fn boot_reconcile(daemon: &Arc<AkortDaemon>) -> Result<ReconcileReport, DaemonError> {
    let lanes = daemon
        .mesh()
        .peer_lanes()
        .ok_or_else(|| DaemonError::Containment(PEER_LANES_DISABLED.into()))?;
    let rows = daemon
        .query_ledger(|sql| {
            let mut statement = sql.prepare(&format!(
                "SELECT dispatch_id, repo_id, trust_profile, slot_id, lane_id, tip_sha FROM dispatch_worktrees
                 WHERE state IN {ACTIVE_SQL} ORDER BY dispatch_id"
            ))?;
            let keys = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            keys.into_iter()
                .map(|(id, repo, trust, slot, lane, tip)| {
                    let row = load(sql, &id)
                        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
                        .ok_or_else(|| DaemonError::Invalid(format!("row {id} vanished")))?;
                    Ok(Unfinished {
                        dispatch_id: id,
                        repo_id: repo,
                        trust_profile: trust,
                        slot_id: slot,
                        lane_id: lane.unwrap_or_default(),
                        tip_sha: tip.unwrap_or_default(),
                        row,
                    })
                })
                .collect::<Result<Vec<_>, DaemonError>>()
        })
        .await
        .map_err(into_daemon)?;
    let mut report = ReconcileReport::default();
    if !rows.is_empty() {
        let host = Arc::new((lanes.host)(daemon)?);
        for unfinished in rows {
            let id = unfinished.dispatch_id.clone();
            match reconcile_row(daemon, &lanes, &host, unfinished).await {
                Ok(()) => report.settled.push(id),
                Err(error) => {
                    tracing::error!(%error, dispatch = %id, "peer lane exit unproven at boot; row and slot kept");
                    stop_unsettled(daemon, &id).await?;
                    report.unproven.push(id);
                }
            }
        }
    }
    if let Err(error) = release_terminal_claims(daemon, &lanes, true).await {
        tracing::warn!(%error, "boot left terminal slot claims for the sweep");
    }
    lanes
        .ready
        .store(true, std::sync::atomic::Ordering::Release);
    Ok(report)
}

/// `→ stopping` for a row boot could not settle, before readiness: no command admission, no renewal, no supervisor.
/// [`settle_stopped`] (the tick) or a later boot finishes it once every exit is proven.
async fn stop_unsettled(daemon: &Arc<AkortDaemon>, dispatch_id: &str) -> Result<(), DaemonError> {
    let id = dispatch_id.to_owned();
    write(daemon, move |sql, _| {
        sql.execute(
            &format!("UPDATE dispatch_worktrees SET state = 'stopping' WHERE dispatch_id = ?1 AND {STOPPABLE}"),
            params![id],
        )
        .map_err(internal)
    })
    .await
    .map(drop)
    .map_err(into_daemon)
}

/// An active `dispatch_worktrees` row found at boot.
struct Unfinished {
    dispatch_id: String,
    repo_id: String,
    trust_profile: String,
    slot_id: String,
    lane_id: String,
    tip_sha: String,
    row: LaneRow,
}

async fn reconcile_row(
    daemon: &Arc<AkortDaemon>,
    lanes: &Arc<PeerLanes>,
    host: &Arc<DispatchHost>,
    unfinished: Unfinished,
) -> Result<(), DaemonError> {
    let Unfinished {
        dispatch_id,
        repo_id,
        trust_profile,
        slot_id: persisted_slot,
        lane_id,
        tip_sha,
        row,
    } = unfinished;
    let dispatch_id = dispatch_id.as_str();
    let proof = match row.identity.clone() {
        Some(mut identity) => {
            let ledger = LaneLedger::new(daemon, dispatch_id, row.fence, None);
            host.launcher
                .recover(ledger.as_ref(), &mut identity, true)
                .await?;
            Some(identity)
        }
        None => None,
    };
    let id = dispatch_id.to_owned();
    let (unproven, commands) = daemon
        .query_ledger(move |sql| {
            Ok((
                super::remote_command::has_unproven(sql, &id)?,
                latest_command_exit(sql, &id)?,
            ))
        })
        .await
        .map_err(into_daemon)?;
    if unproven {
        return Err(DaemonError::Containment(format!(
            "{dispatch_id} has attached commands without exit proof; the lane and its slot stay quarantined"
        )));
    }
    let pool = || open_pool(lanes, host, &row.origin, &repo_id, &trust_profile);
    if row.state == LaneState::Returning
        && let Some(identity) = proof.clone().filter(|p| p.exited_at_ms.is_some())
        && !persisted_slot.is_empty()
    {
        let pool = pool()?;
        let slot = rebuild_slot(&pool, dispatch_id, &persisted_slot)
            .ok_or_else(|| DaemonError::Invalid(format!("unreadable slot_id {persisted_slot}")))?;
        let run = ReturnRun {
            daemon: daemon.clone(),
            lanes: lanes.clone(),
            host: host.clone(),
            pool,
            slot,
            scope: ReturnScope {
                dispatch_id: dispatch_id.to_owned(),
                lane_id,
                repo_id,
                owner_epoch: row.owner_epoch,
                dispatch_fence: row.fence,
                base_sha: tip_sha.clone(),
                dispatched_sha: tip_sha,
            },
            origin: row.origin.clone(),
            identity,
            exit_code: row.exit_code,
            commands,
        };
        return boot_return(run).await;
    }
    let settled = match proof.clone() {
        Some(identity) => Proof::Run(identity),
        None => Proof::NeverLaunched,
    };
    settle_terminal(
        daemon,
        lanes,
        dispatch_id,
        settled,
        row.exit_code,
        commands,
        None,
    )
    .await
    .map_err(into_daemon)?;
    if persisted_slot.is_empty() && row.state == LaneState::Starting {
        return Ok(());
    }
    let freed = match proof {
        Some(identity) => Freed::Run(identity),
        None => Freed::NeverLaunched,
    };
    let released =
        release_claims(daemon, lanes, &host.launcher, &pool()?, dispatch_id, freed).await;
    if let Err(error) = released {
        tracing::warn!(%error, dispatch = %dispatch_id, "boot reconcile left the slot claim");
    }
    Ok(())
}

/// The latest recorded exit among `dispatch_id`'s attached commands, for the notice's `acked_at`.
fn latest_command_exit(sql: &Connection, dispatch_id: &str) -> rusqlite::Result<Option<i64>> {
    sql.query_row(
        "SELECT MAX(sandbox_exited_at_ms) FROM remote_commands WHERE dispatch_id = ?1",
        params![dispatch_id],
        |r| r.get(0),
    )
}

const TERMINAL_SQL: &str = "('returned', 'no_change', 'cancelled', 'expired', 'failed')";
const RECLAIM_BATCH: i64 = 64;
/// How long one tick waits for a stopping lane's command recovery before leaving the row `stopping` for the next tick.
const RECOVERY_BOUND: Duration = Duration::from_secs(30);

/// A terminal row whose slot claim may still be held.
struct HeldClaim {
    dispatch_id: String,
    origin: String,
    repo_id: String,
    trust_profile: String,
    identity: Option<ProcIdentity>,
    unproven: bool,
}

/// Frees the claims of terminal rows a crash or a dropped driver left held, after their commands' exit proof.
/// `unbound` (boot only) adds rows that crashed before their `slot_id` write, which the held-slot index omits.
async fn release_terminal_claims(
    daemon: &Arc<AkortDaemon>,
    lanes: &Arc<PeerLanes>,
    unbound: bool,
) -> Result<(), DaemonError> {
    let slot_filter = if unbound { "" } else { "AND slot_id <> ''" };
    let query = format!(
        "SELECT dispatch_id, origin_env_id, repo_id, trust_profile FROM dispatch_worktrees
         WHERE slot_released_at_ms IS NULL {slot_filter} AND state IN {TERMINAL_SQL} AND dispatch_id > ?1
         ORDER BY dispatch_id LIMIT ?2"
    );
    let (mut after, mut host) = (String::new(), None);
    loop {
        let (query, cursor) = (query.clone(), after.clone());
        let page = daemon
            .query_ledger(move |sql| {
                let keys = sql
                    .prepare(&query)?
                    .query_map(params![cursor, RECLAIM_BATCH], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?
                    .collect::<rusqlite::Result<Vec<(String, String, String, String)>>>()?;
                keys.into_iter()
                    .map(|(dispatch_id, origin, repo_id, trust_profile)| {
                        let identity = load(sql, &dispatch_id)
                            .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
                            .and_then(|row| row.identity);
                        let unproven = super::remote_command::has_unproven(sql, &dispatch_id)?;
                        Ok(HeldClaim {
                            dispatch_id,
                            origin,
                            repo_id,
                            trust_profile,
                            identity,
                            unproven,
                        })
                    })
                    .collect::<Result<Vec<_>, DaemonError>>()
            })
            .await
            .map_err(into_daemon)?;
        let full = i64::try_from(page.len()).unwrap_or(i64::MAX) >= RECLAIM_BATCH;
        for held in page {
            after.clone_from(&held.dispatch_id);
            let id = held.dispatch_id.as_str();
            if lanes.live(id).is_some() || lanes.uploads.lock().contains_key(id) {
                continue;
            }
            let freed = match held.identity {
                _ if held.unproven => {
                    tracing::error!(dispatch = %id, "terminal lane has unproven commands; slot kept");
                    continue;
                }
                Some(identity) if identity.exited_at_ms.is_some() => Freed::Run(identity),
                Some(_) => {
                    tracing::error!(dispatch = %id, "terminal lane without an exit proof; slot kept");
                    continue;
                }
                None => Freed::NeverLaunched,
            };
            let host = match &host {
                Some(host) => host,
                None => host.insert((lanes.host)(daemon)?),
            };
            let released = match open_pool(
                lanes,
                host,
                &held.origin,
                &held.repo_id,
                &held.trust_profile,
            ) {
                Ok(pool) => release_claims(daemon, lanes, &host.launcher, &pool, id, freed).await,
                Err(error) => Err(error),
            };
            if let Err(error) = released {
                tracing::warn!(%error, dispatch = %id, "terminal slot claim left for the next sweep");
            }
        }
        if !full {
            return Ok(());
        }
    }
}

/// Settles driverless `stopping` rows (boot's [`stop_unsettled`]) once the lane's exit is recorded and
/// `drain_attached` proves every attached command exited; their claims are then freed as terminal.
async fn settle_stopped(
    daemon: &Arc<AkortDaemon>,
    lanes: &Arc<PeerLanes>,
) -> Result<(), DaemonError> {
    let (mut after, mut host) = (String::new(), None);
    loop {
        let cursor = after.clone();
        let page = daemon
            .query_ledger(move |sql| {
                let ids = sql
                    .prepare(
                        "SELECT dispatch_id FROM dispatch_worktrees
                         WHERE state = 'stopping' AND dispatch_id > ?1 ORDER BY dispatch_id LIMIT ?2",
                    )?
                    .query_map(params![cursor, RECLAIM_BATCH], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                ids.into_iter()
                    .map(|id| {
                        let row = load(sql, &id)
                            .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?;
                        Ok((id, row))
                    })
                    .collect::<Result<Vec<_>, DaemonError>>()
            })
            .await
            .map_err(into_daemon)?;
        let full = i64::try_from(page.len()).unwrap_or(i64::MAX) >= RECLAIM_BATCH;
        for (id, row) in page {
            after.clone_from(&id);
            let Some(row) = row else { continue };
            if lanes.live(&id).is_some() || lanes.uploads.lock().contains_key(&id) {
                continue;
            }
            let proof = match row.identity {
                Some(identity) if identity.exited_at_ms.is_some() => Proof::Run(identity),
                Some(_) => continue,
                None => Proof::NeverLaunched,
            };
            let host = match &host {
                Some(host) => host,
                None => host.insert((lanes.host)(daemon)?),
            };
            let killed = watch::channel(true).1;
            let drained = tokio::select! {
                drained = super::remote_command::drain_attached(daemon, &host.launcher, &id, killed) => drained,
                _ = daemon.mesh().clock().boottime_deadline(RECOVERY_BOUND) => Err(DaemonError::Containment(
                    format!("no exit proof within {RECOVERY_BOUND:?}"),
                )),
            };
            let commands = match drained {
                Ok(latest) => latest,
                Err(error) => {
                    tracing::warn!(%error, dispatch = %id, "stopping lane's commands still unproven");
                    continue;
                }
            };
            if let Err(status) =
                settle_terminal(daemon, lanes, &id, proof, row.exit_code, commands, None).await
            {
                tracing::warn!(%status, dispatch = %id, "stopping lane left for the next sweep");
            }
        }
        if !full {
            return Ok(());
        }
    }
}

/// Runs [`settle_stopped`] then [`release_terminal_claims`] off the sweep tick, one runner at a time. Each recovery
/// waits at most [`RECOVERY_BOUND`] (its kill is already issued), so a stuck command never starves the claim pass.
fn wake_reclaim(daemon: &Arc<AkortDaemon>, lanes: &Arc<PeerLanes>) {
    if lanes.require_ready().is_err() || lanes.reclaim_running.swap(true, Ordering::AcqRel) {
        return;
    }
    let (daemon, lanes) = (daemon.clone(), lanes.clone());
    tokio::spawn(async move {
        if let Err(error) = settle_stopped(&daemon, &lanes).await {
            tracing::warn!(%error, "driverless stopping lanes left for the next sweep");
        }
        let released = release_terminal_claims(&daemon, &lanes, false).await;
        lanes.reclaim_running.store(false, Ordering::Release);
        lanes.bump();
        if let Err(error) = released {
            tracing::warn!(%error, "terminal slot claim sweep failed");
        }
    });
}

/// Frees every pool claim naming `dispatch_id`, including one taken before its `slot_id` write; with none left,
/// only stamps `slot_released_at_ms`.
async fn release_claims(
    daemon: &Arc<AkortDaemon>,
    lanes: &PeerLanes,
    launcher: &LaneLauncher,
    pool: &WorktreePool,
    dispatch_id: &str,
    freed: Freed,
) -> Result<(), DaemonError> {
    let claims: Vec<Slot> = pool
        .claims()
        .await?
        .into_iter()
        .map(|claim| claim.slot)
        .filter(|slot| slot.dispatch_id == dispatch_id)
        .collect();
    if claims.is_empty() {
        return stamp_released(daemon, dispatch_id).await;
    }
    for slot in claims {
        release_slot(daemon, lanes, launcher, pool, slot, freed.clone()).await?;
    }
    Ok(())
}

/// Boot of a `returning` row with a proven exit: reap the claim's git cgroups first, then replay the committed
/// return (an `out` only with its attested bundle), or refinalize under the writer predicate when none committed.
async fn boot_return(run: ReturnRun) -> Result<(), DaemonError> {
    run.host
        .launcher
        .reap_prefix(WorktreePool::claim_prefix(&run.slot))
        .await?;
    let id = run.id().to_owned();
    let bytes: Option<Vec<u8>> = run
        .daemon
        .query_ledger(move |sql| {
            Ok(sql.query_row(
                "SELECT return_upload FROM dispatch_worktrees WHERE dispatch_id = ?1",
                params![id],
                |r| r.get(0),
            )?)
        })
        .await
        .map_err(into_daemon)?;
    let persisted = match bytes.map(|bytes| stored_return(&bytes, &run.slot)) {
        None => None,
        Some(Ok(upload)) => Some(upload),
        Some(Err(detail)) => {
            run.settle(Some(capped(detail)))
                .await
                .map_err(into_daemon)?;
            let freed = Freed::Run(run.identity.clone());
            let released = release_slot(
                &run.daemon,
                &run.lanes,
                &run.host.launcher,
                &run.pool,
                run.slot.clone(),
                freed,
            )
            .await;
            if let Err(error) = released {
                tracing::warn!(%error, dispatch = %run.id(), "unreplayable return kept its slot");
            }
            return Ok(());
        }
    };
    run.lanes.upload(run.id());
    tokio::spawn(run.run(persisted, None));
    Ok(())
}

fn into_daemon(status: Status) -> DaemonError {
    match status.code() {
        tonic::Code::FailedPrecondition | tonic::Code::Unavailable => {
            DaemonError::Containment(status.message().to_owned())
        }
        code => DaemonError::Invalid(format!("{code:?}: {}", status.message())),
    }
}

pub async fn start_remote_lane(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::StartRemoteLaneRequest,
) -> Result<v1::Receipt, DaemonError> {
    start(daemon, ctx, request).await.map_err(into_daemon)
}

pub async fn renew_dispatch_lease(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::RenewDispatchLeaseRequest,
) -> Result<v1::Receipt, DaemonError> {
    renew(daemon, ctx, request).await.map_err(into_daemon)
}

/// Peer-side cancel: kills the lane's cgroup, waits for exit proof, then emits `CancelAck`.
pub async fn cancel_lane(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    dispatch_id: &str,
    dispatch_fence: u64,
) -> Result<Option<v1::CancelAck>, DaemonError> {
    match cancel(daemon, ctx, dispatch_id, dispatch_fence).await {
        Ok(Cancelled::Acked(ack)) => Ok(Some(ack)),
        Ok(_) => Ok(None),
        Err(status) => Err(into_daemon(status)),
    }
}

/// `peer_mesh_service!` handler: keeps PERMISSION_DENIED for fence/orphan refusals.
pub async fn start_remote_lane_rpc(
    daemon: &Arc<AkortDaemon>,
    request: Request<v1::StartRemoteLaneRequest>,
) -> Result<v1::Receipt, Status> {
    let ctx = super::conn_ctx(&request);
    start(daemon, &ctx, request.into_inner()).await
}

pub async fn renew_dispatch_lease_rpc(
    daemon: &Arc<AkortDaemon>,
    request: Request<v1::RenewDispatchLeaseRequest>,
) -> Result<v1::Receipt, Status> {
    let ctx = super::conn_ctx(&request);
    renew(daemon, &ctx, request.into_inner()).await
}

/// The origin's forwarded `CancelDispatch` arriving at this peer.
pub async fn cancel_dispatch_rpc(
    daemon: &Arc<AkortDaemon>,
    request: Request<v1::CancelDispatchRequest>,
) -> Result<v1::Receipt, Status> {
    let ctx = super::conn_ctx(&request);
    let request = request.into_inner();
    let cancelled = cancel(daemon, &ctx, &request.dispatch_id, request.dispatch_fence).await?;
    Ok(cancel_receipt(
        request.meta.as_ref(),
        &caller(&ctx)?,
        &request.dispatch_id,
        &cancelled,
    ))
}

/// COMPLETED; a tombstone answer names `Ref{dispatch_tombstones, dispatch, fence, caller}`, the origin's E3 receipt.
fn cancel_receipt(
    meta: Option<&v1::CommandMeta>,
    caller: &str,
    dispatch_id: &str,
    cancelled: &Cancelled,
) -> v1::Receipt {
    let mut receipt = receipt(meta);
    if let Cancelled::Tombstoned(fence) = cancelled {
        receipt.result = Some(v1::Ref {
            kind: "dispatch_tombstones".into(),
            id: dispatch_id.to_owned(),
            revision: *fence,
            environment_id: caller.to_owned(),
        });
    }
    receipt
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use tokio::sync::Notify;

    use super::*;
    use crate::daemon::DaemonConfig;
    use crate::mesh::clock::FakeBootClock;
    use crate::mesh::{BootClock, ChannelBinding, Locality, MeshPeer, PeerPin, Transport};

    fn scope() -> ReturnScope {
        ReturnScope {
            dispatch_id: "d1".into(),
            lane_id: "lane-1".into(),
            repo_id: "repo1".into(),
            owner_epoch: 3,
            dispatch_fence: 7,
            base_sha: "a".repeat(40),
            dispatched_sha: "b".repeat(40),
        }
    }

    fn exited() -> ProcIdentity {
        ProcIdentity {
            cgroup_path: "/sys/fs/cgroup/akortd-runs/run-r1".into(),
            shim_pid: Some(1),
            start_identity: Some("1".into()),
            boot_id: "b".into(),
            state: ProcState::Exited,
            exited_at_ms: Some(1_000),
        }
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new(prefix: &str) -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            Self(PathBuf::from(format!(
                "/tmp/{prefix}-{}",
                &id[id.len() - 8..]
            )))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn outbox_ids_are_deterministic() {
        assert_eq!(cancel_ack_id("d1", 7), "cancel_ack:d1:7");
        assert_eq!(cancel_ack_id("d1", 7), cancel_ack_id("d1", 7));
        assert_ne!(cancel_ack_id("d1", 7), cancel_ack_id("d1", 8));
        assert_eq!(heartbeat_id("d1", 7, 2), "heartbeat:d1:7:2");
        assert_ne!(heartbeat_id("d1", 7, 2), heartbeat_id("d1", 7, 3));
    }

    #[test]
    fn policy_refuses_unlisted_origins_profiles_and_overflow() {
        let policy = AcceptPolicy {
            origins: Some(["env-a".to_owned()].into()),
            trust_profiles: Some(["trusted".to_owned()].into()),
            max_concurrent: 1,
        };
        policy.check("env-a", "trusted", 0).expect("accepted");
        assert!(policy.check("env-b", "trusted", 0).is_err());
        assert!(policy.check("env-a", "untrusted", 0).is_err());
        assert!(policy.check("env-a", "trusted", 1).is_err());
        let default = AcceptPolicy::default();
        default
            .check("env-b", "any", 1)
            .expect("pinned peers, cap 2");
        assert!(default.check("env-b", "any", 2).is_err());
    }

    #[test]
    fn out_and_no_change_are_signed_and_distinguished() {
        let key = SigningKey::from_bytes(&[9; 32]);
        let scope = scope();
        assert!(!changed(b"", &scope.dispatched_sha, &scope.dispatched_sha));
        assert!(changed(
            b"1 .M x",
            &scope.dispatched_sha,
            &scope.dispatched_sha
        ));
        assert!(changed(b"", &"c".repeat(40), &scope.dispatched_sha));

        let digest = "0f".repeat(32);
        let LaneReturn::Out(out) = out_return(
            &key,
            &scope,
            "refs/akort/out",
            &"c".repeat(40),
            &digest,
            &[],
        )
        .expect("out") else {
            panic!("expected out");
        };
        let OutReturn {
            manifest,
            attestation,
        } = *out;
        assert_eq!(
            manifest.expected_prerequisites,
            vec![scope.dispatched_sha.clone()]
        );
        bundle::verify_manifest(key.verifying_key().as_bytes(), &manifest).expect("manifest");
        let message = canon::lane_return_attestation(&canon::LaneReturnFields {
            dispatch_id: "d1",
            lane_id: "lane-1",
            repo_id: "repo1",
            owner_epoch: 3,
            dispatch_fence: 7,
            base_sha: &scope.base_sha,
            dispatched_sha: &scope.dispatched_sha,
            result_head_sha: &"c".repeat(40),
            bundle_sha256: &digest,
            test_artifact_refs: &[],
        });
        canon::verify(
            key.verifying_key().as_bytes(),
            &message,
            &attestation.sender_ed25519_sig,
        )
        .expect("attestation");

        for bad in ["0F".repeat(32), "0f".repeat(31), "zz".repeat(32)] {
            assert!(
                out_return(&key, &scope, "refs/akort/out", &"c".repeat(40), &bad, &[]).is_err(),
                "{bad}"
            );
        }

        let LaneReturn::NoChange(manifest) = no_change_return(&key, &scope, "tree", &[]) else {
            panic!("expected no change");
        };
        let message = canon::no_change_return(&canon::NoChangeReturnFields {
            dispatch_id: "d1",
            lane_id: "lane-1",
            repo_id: "repo1",
            dispatched_sha: &scope.dispatched_sha,
            clean_tree_digest: "tree",
            test_artifact_refs: &[],
            owner_epoch: 3,
            dispatch_fence: 7,
        });
        canon::verify(
            key.verifying_key().as_bytes(),
            &message,
            &manifest.sender_ed25519_sig,
        )
        .expect("no-change signature");
    }

    #[test]
    fn cancel_ack_carries_an_exit_proof() {
        let mut running = exited();
        running.state = ProcState::Running;
        running.exited_at_ms = None;
        assert!(cancel_ack("d1", 7, 3, &ExitProof::Run(running), None).is_err());
        let mut unrecorded = exited();
        unrecorded.exited_at_ms = None;
        assert!(cancel_ack("d1", 7, 3, &ExitProof::Run(unrecorded), None).is_err());

        let payload = cancel_ack("d1", 7, 3, &ExitProof::Run(exited()), Some(137)).expect("ack");
        let Some(v1::peer_payload::Kind::CancelAck(ack)) = payload.kind else {
            panic!("expected CancelAck");
        };
        assert!(ack.exit_proven);
        assert_eq!(
            (ack.dispatch_fence, ack.owner_epoch, ack.exit_code),
            (7, 3, Some(137))
        );
        cancel_ack("d1", 7, 3, &ExitProof::NeverLaunched { at_ms: 5 }, None)
            .expect("a never-launched lane has nothing to prove");
    }

    #[tokio::test]
    async fn fence_is_read_through_one_accessor_and_never_decreases() {
        let fx = Fixture::new("akf");
        let daemon = AkortDaemon::open(DaemonConfig::new(fx.0.join("state"))).expect("daemon");
        let outcome = daemon
            .host(|tx| {
                let sql = tx.sql();
                let run = || -> Result<_, DaemonError> {
                    let missing = current_fence(sql, "d1")?;
                    sql.execute(
                        "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id, origin_env_id, lease_expires_at, state, last_contact_ms)
                         VALUES ('d1', 'repo', 'trusted', 'pool-0', 'env-a', 10, 'running', 1)",
                        [],
                    )?;
                    let initial = current_fence(sql, "d1")?;
                    let advanced = advance_fence(sql, "d1", "env-a", 2, 5)?;
                    let same = advance_fence(sql, "d1", "env-a", 2, 5)?;
                    let lower_fence = advance_fence(sql, "d1", "env-a", 2, 4)?;
                    let lower_epoch = advance_fence(sql, "d1", "env-a", 1, 9)?;
                    let foreign = advance_fence(sql, "d1", "env-b", 3, 9)?;
                    let raw_decrease = sql
                        .execute("UPDATE dispatch_worktrees SET dispatch_fence = 1 WHERE dispatch_id = 'd1'", [])
                        .is_ok();
                    let flags = [advanced, same, lower_fence, lower_epoch, foreign, raw_decrease];
                    Ok((missing, initial, flags, current_fence(sql, "d1")?))
                };
                Ok(run().map_err(|error| error.to_string()))
            })
            .await
            .expect("host")
            .expect("decide")
            .expect("fence");
        assert_eq!(outcome.0, None);
        assert_eq!(outcome.1, Some(("env-a".to_owned(), 1, 0)));
        assert_eq!(outcome.2, [true, true, false, false, false, false]);
        assert_eq!(outcome.3, Some(("env-a".to_owned(), 2, 5)));
    }

    const ORIGIN: &str = "env-o";
    const OTHER: &str = "env-x";

    #[derive(Default)]
    struct RecordingLink {
        messages: Mutex<Vec<(String, String, v1::PeerPayload)>>,
        returns: Mutex<Vec<(ReturnUpload, u64)>>,
        /// Deliveries still to refuse with UNAVAILABLE (the origin is offline).
        fail_deliveries: std::sync::atomic::AtomicUsize,
        attempts: std::sync::atomic::AtomicUsize,
        delivered: Notify,
        /// Returns still to leave hanging forever (a crash mid-delivery); each one signals `return_started`.
        hold_returns: std::sync::atomic::AtomicUsize,
        return_started: Notify,
        /// Answers for the next return attempts, in order; once empty every return is accepted.
        return_script: Mutex<std::collections::VecDeque<Result<v1::BundleReceipt, Status>>>,
        /// Every upload the link was asked to send, answered or not.
        return_attempts: Mutex<Vec<ReturnUpload>>,
        /// Heartbeat sends hang forever (a slow origin); each one signals `heartbeat_parked`.
        park_heartbeats: std::sync::atomic::AtomicBool,
        heartbeat_parked: Notify,
    }

    impl RecordingLink {
        fn script_returns(
            &self,
            answers: impl IntoIterator<Item = Result<v1::BundleReceipt, Status>>,
        ) {
            self.return_script.lock().extend(answers);
        }
    }

    impl PeerLink for RecordingLink {
        fn deliver<'a>(
            &'a self,
            _daemon: &'a Arc<AkortDaemon>,
            env_id: &'a str,
            message_id: &'a str,
            payload: v1::PeerPayload,
        ) -> Io<'a, Result<(), Status>> {
            use std::sync::atomic::Ordering;
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let refuse = self
                .fail_deliveries
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            if refuse {
                return Box::pin(async { Err(Status::unavailable("origin offline")) });
            }
            if message_id.starts_with("heartbeat:") && self.park_heartbeats.load(Ordering::SeqCst) {
                self.heartbeat_parked.notify_one();
                return Box::pin(std::future::pending());
            }
            self.messages
                .lock()
                .push((env_id.to_owned(), message_id.to_owned(), payload));
            self.delivered.notify_one();
            Box::pin(async { Ok(()) })
        }

        fn return_lane<'a>(
            &'a self,
            _daemon: &'a Arc<AkortDaemon>,
            _env_id: &'a str,
            upload: ReturnUpload,
        ) -> Io<'a, Result<v1::BundleReceipt, Status>> {
            self.return_attempts.lock().push(upload.clone());
            let held = self
                .hold_returns
                .try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |left| left.checked_sub(1),
                )
                .is_ok();
            if held {
                self.return_started.notify_one();
                return Box::pin(std::future::pending());
            }
            if let Some(answer) = self.return_script.lock().pop_front() {
                return Box::pin(async move { answer });
            }
            let bytes = upload
                .bundle
                .as_ref()
                .and_then(|path| std::fs::metadata(path).ok())
                .map_or(0, |meta| meta.len());
            let dispatch_id = upload.dispatch_id.clone();
            self.returns.lock().push((upload, bytes));
            Box::pin(async move {
                Ok(v1::BundleReceipt {
                    dispatch_id,
                    accepted: true,
                    ..Default::default()
                })
            })
        }
    }

    fn host_git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(repo)
            .args(args)
            .output()
            .expect("host git");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    struct Lanes {
        fx: Fixture,
        clock: Arc<FakeBootClock>,
        daemon: Arc<AkortDaemon>,
        lanes: Arc<PeerLanes>,
        link: Arc<RecordingLink>,
        tip: String,
        script: Option<String>,
    }

    fn install_lanes(
        daemon: &Arc<AkortDaemon>,
        script: Option<&str>,
        link: &Arc<RecordingLink>,
    ) -> Arc<PeerLanes> {
        let lanes = PeerLanes::new(
            AcceptPolicy {
                origins: Some([ORIGIN.to_owned()].into()),
                trust_profiles: None,
                max_concurrent: 2,
            },
            Arc::new(ContainedAgentRunner {
                state_dir: daemon.state_dir().to_path_buf(),
            }),
            script.map(|script| LaneCommand {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
            }),
            RunLimits {
                memory_bytes: 512 * 1024 * 1024,
                pids: 64,
                cpu_millicores: 1000,
                fsize_bytes: None,
                nofile: Some(256),
            },
            link.clone(),
        )
        .with_host(Arc::new(test_host));
        let lanes = Arc::new(lanes);
        install(daemon, lanes.clone()).expect("install");
        lanes
    }

    /// `DispatchHost::for_daemon` with the libtest shim instead of the akortd binary.
    fn test_host(daemon: &Arc<AkortDaemon>) -> Result<DispatchHost, DaemonError> {
        DispatchHost::new(
            daemon,
            lane_process::test_launcher(daemon.mesh(), crate::SHIM_ENTRY),
        )
    }

    fn code<T>(result: Result<T, Status>) -> Result<(), tonic::Code> {
        result.map(|_| ()).map_err(|status| status.code())
    }

    fn peer_ctx(env_id: &str) -> ConnCtx {
        ConnCtx {
            locality: Locality::Remote,
            transport: Transport::MeshNoise,
            binding: ChannelBinding::Noise([4; 32]),
            mesh_peer: Some(MeshPeer {
                env_id: env_id.to_owned(),
                noise_static: [1; 32],
            }),
            device_static: None,
        }
    }

    impl Lanes {
        async fn new(script: Option<&str>) -> Self {
            let fx = Fixture::new("akl7");
            let (state, work) = (fx.0.join("state"), fx.0.join("work"));
            std::fs::create_dir_all(&state).expect("state");
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("epoch")
                .as_millis();
            let clock = Arc::new(FakeBootClock::new(i64::try_from(now).expect("ms")));
            let daemon = AkortDaemon::open(
                DaemonConfig::new(&state)
                    .with_mesh_work_root(&work)
                    .with_mesh_clock(clock.clone()),
            )
            .expect("daemon");
            let host = test_host(&daemon).expect("host");
            let mirror = host.layout.mirror(ORIGIN, "repo1").expect("mirror");
            host.owned_repo(&mirror, Vec::new()).expect("mirror init");
            let src = fx.0.join("src");
            std::fs::create_dir_all(&src).expect("src");
            host_git(&src, &["init", "-q", "-b", "main"]);
            std::fs::write(src.join("a.txt"), "a\n").expect("a");
            host_git(&src, &["add", "-A"]);
            host_git(&src, &["commit", "-q", "-m", "one"]);
            let tip = host_git(&src, &["rev-parse", "HEAD"]);
            host_git(
                &src,
                &[
                    "push",
                    "-q",
                    mirror.to_str().expect("utf8"),
                    "main:refs/akort/staging/d1/a1",
                ],
            );
            daemon
                .host(|tx| {
                    for (env, key) in [(ORIGIN, 1u8), (OTHER, 2u8)] {
                        let pin = PeerPin {
                            env_id: env.into(),
                            ed25519_pub: [key; 32],
                            noise_x25519_pub: [key; 32],
                            sealing_x25519_pub: [key; 32],
                            revoked: false,
                        };
                        crate::mesh::pin_peer(tx, &pin, 1)?;
                    }
                    Ok(())
                })
                .await
                .expect("host")
                .expect("pins");
            let link = Arc::new(RecordingLink::default());
            let lanes = install_lanes(&daemon, script, &link);
            boot_reconcile(&daemon).await.expect("reconcile");
            Self {
                fx,
                clock,
                daemon,
                lanes,
                link,
                tip,
                script: script.map(str::to_owned),
            }
        }

        /// The crash half of a gate: shut the daemon down, reopen its state, install fresh lanes, no reconcile yet.
        fn reopen(self) -> Self {
            let Self {
                fx,
                clock,
                daemon,
                lanes,
                link,
                tip,
                script,
            } = self;
            lanes.abandon_supervisors();
            daemon.shutdown();
            drop((daemon, lanes));
            let config = DaemonConfig::new(fx.0.join("state"))
                .with_mesh_work_root(fx.0.join("work"))
                .with_mesh_clock(clock.clone());
            let daemon = AkortDaemon::open(config).expect("reopen");
            let lanes = install_lanes(&daemon, script.as_deref(), &link);
            Self {
                fx,
                clock,
                daemon,
                lanes,
                link,
                tip,
                script,
            }
        }

        async fn stage(&self, dispatch_id: &str, fence: u64) {
            let now = self.daemon.mesh().clock().now_ms();
            stage_attempt(&self.daemon, dispatch_id, &self.tip, fence, now).await;
        }

        /// Stages `dispatch_id` at `fence` and starts it; the lane launches in its daemon-owned task.
        async fn launch(&self, dispatch_id: &str, fence: u64) {
            self.stage(dispatch_id, fence).await;
            start(
                &self.daemon,
                &peer_ctx(ORIGIN),
                self.request(dispatch_id, fence),
            )
            .await
            .expect("start");
        }

        fn live(&self, dispatch_id: &str) -> Arc<LiveLane> {
            self.lanes.live(dispatch_id).expect("a live driver")
        }

        async fn ack(&self, dispatch_id: &str, fence: u64) -> v1::CancelAck {
            outbox_ack(&self.daemon, dispatch_id, fence)
                .await
                .expect("a queued CancelAck")
        }

        /// `(state, sandbox_proc_state, sandbox_exited_at_ms, failure_detail, has return_upload)`.
        async fn settled_row(
            &self,
            dispatch_id: &str,
        ) -> (String, Option<String>, Option<i64>, Option<String>, bool) {
            let id = dispatch_id.to_owned();
            self.daemon
                .query_ledger(move |sql| {
                    Ok(sql.query_row(
                        "SELECT state, sandbox_proc_state, sandbox_exited_at_ms, failure_detail,
                                return_upload IS NOT NULL
                         FROM dispatch_worktrees WHERE dispatch_id = ?1",
                        params![id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )?)
                })
                .await
                .expect("row")
        }

        fn hold_record(&self, state: ProcState, after: bool) -> Arc<TestHold> {
            let hold = TestHold::new();
            *self.lanes.record_hold.lock() = Some(RecordHold {
                state,
                after,
                hold: hold.clone(),
            });
            hold
        }

        /// Launches `d1` at fence 1 and parks it at B0's last wait; the slot checkout's git runs pass that point first.
        async fn lane_last_wait(&self) -> crate::mesh::failpoint::Barrier {
            let spawned = self.hold_record(ProcState::Spawning, true);
            self.launch("d1", 1).await;
            spawned.reached().await;
            let barrier = self
                .daemon
                .mesh()
                .failpoints()
                .barrier(Point::LaneProcessAfterSpawnBeforeGate);
            spawned.release();
            barrier.reached().await;
            barrier
        }

        fn advance_past(&self, at_ms: i64) {
            let by = at_ms + 1_000 - self.clock.now_ms();
            self.clock
                .advance(Duration::from_millis(u64::try_from(by).unwrap_or(0)));
        }

        async fn lease(&self, dispatch_id: &str) -> i64 {
            let id = dispatch_id.to_owned();
            self.daemon
                .query_ledger(move |sql| {
                    Ok(sql.query_row(
                        "SELECT lease_expires_at FROM dispatch_worktrees WHERE dispatch_id = ?1",
                        params![id],
                        |r| r.get(0),
                    )?)
                })
                .await
                .expect("lease")
        }

        fn request(&self, dispatch_id: &str, fence: u64) -> v1::StartRemoteLaneRequest {
            let lease = self.daemon.mesh().clock().now_ms() + 600_000;
            v1::StartRemoteLaneRequest {
                meta: None,
                dispatch_id: dispatch_id.into(),
                lane_id: "lane-1".into(),
                repo_id: "repo1".into(),
                attempt_id: "a1".into(),
                staging_ref: format!("refs/akort/staging/{dispatch_id}/a1"),
                tip_sha: self.tip.clone(),
                owner_epoch: 1,
                dispatch_fence: fence,
                trust_profile: "trusted".into(),
                lease_expires_at: canon::timestamp_from_ms(lease as u64).ok(),
            }
        }

        fn renewal(&self, dispatch_id: &str, fence: u64) -> v1::RenewDispatchLeaseRequest {
            let lease = self.daemon.mesh().clock().now_ms() + 900_000;
            v1::RenewDispatchLeaseRequest {
                meta: None,
                dispatch_id: dispatch_id.into(),
                dispatch_fence: fence,
                lease_expires_at: canon::timestamp_from_ms(lease as u64).ok(),
            }
        }

        async fn row(&self, dispatch_id: &str) -> (String, String, Option<String>) {
            let id = dispatch_id.to_owned();
            self.daemon
                .query_ledger(move |sql| {
                    Ok(sql.query_row(
                        "SELECT state, slot_id, sandbox_cgroup_path FROM dispatch_worktrees WHERE dispatch_id = ?1",
                        params![id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )?)
                })
                .await
                .expect("row")
        }

        fn owner_marker(&self, slot_id: &str) -> PathBuf {
            let index = slot_id.split_once(':').expect("slot id").0;
            let work = std::fs::canonicalize(self.fx.0.join("work")).expect("work");
            work.join(format!("pools/repo1/trusted/pool-{index}.owner"))
        }

        fn slot_dir(&self, slot_id: &str) -> PathBuf {
            let index = slot_id.split_once(':').expect("slot id").0;
            let work = std::fs::canonicalize(self.fx.0.join("work")).expect("work");
            work.join(format!("pools/repo1/trusted/pool-{index}"))
        }

        fn hold_finalize(&self, at: FinalizeAt) -> Arc<TestHold> {
            let hold = TestHold::new();
            *self.lanes.finalize_hold.lock() = Some((at, hold.clone()));
            hold
        }

        /// Commits a change into `d1`'s slot from the host; a lane has no git dir of its own to commit with.
        async fn commit_in_slot(&self) {
            let slot = self.slot_dir(&self.row("d1").await.1);
            let mirror = test_host(&self.daemon)
                .expect("host")
                .layout
                .mirror(ORIGIN, "repo1")
                .expect("mirror");
            std::fs::write(slot.join("tree/new.txt"), "changed\n").expect("write");
            for args in [&["add", "-A"][..], &["commit", "-q", "-m", "lane work"][..]] {
                let out = Command::new("git")
                    .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                    .args(args)
                    .env("GIT_DIR", slot.join("slot.git"))
                    .env("GIT_WORK_TREE", slot.join("tree"))
                    .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", mirror.join("objects"))
                    .output()
                    .expect("git");
                assert!(
                    out.status.success(),
                    "{args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }

        /// Lets `attempts` pending return attempts back off, each after its backoff deadline is armed.
        async fn advance_pending(&self, attempts: u64) {
            let mut pending = self.lanes.pending_returns.subscribe();
            for n in 1..=attempts {
                pending.wait_for(|seen| *seen >= n).await.expect("pending");
                self.clock.advance(RETURN_BACKOFF);
            }
        }

        async fn slot_released_at(&self, dispatch_id: &str) -> Option<i64> {
            let id = dispatch_id.to_owned();
            self.daemon
                .query_ledger(move |sql| {
                    Ok(sql.query_row(
                        "SELECT slot_released_at_ms FROM dispatch_worktrees WHERE dispatch_id = ?1",
                        params![id],
                        |r| r.get(0),
                    )?)
                })
                .await
                .expect("row")
        }

        /// `d1`'s run is proven exited and its finalize is parked at `at`.
        async fn finalize_parked(&self, script_change: bool, at: FinalizeAt) -> Arc<TestHold> {
            let hold = self.hold_finalize(at);
            self.launch("d1", 1).await;
            hold.reached().await;
            if script_change {
                self.commit_in_slot().await;
            }
            hold
        }

        async fn assert_slot_freed(&self, slot_id: &str) {
            assert!(
                !self.owner_marker(slot_id).exists(),
                "the claim is released"
            );
            assert!(
                self.slot_released_at("d1").await.is_some(),
                "slot_released_at_ms is recorded"
            );
        }
    }

    fn refusal() -> v1::BundleReceipt {
        v1::BundleReceipt {
            dispatch_id: "d1".into(),
            accepted: false,
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// An occupied `run-git-<prefix>-<uuid>` cgroup, as a git run of that claim left behind by a crash.
    fn occupied_git_cgroup(prefix: &str) -> (PathBuf, std::process::Child) {
        let runs = CgroupRoot::ensure()
            .expect("delegated cgroup v2")
            .runs
            .clone();
        let path = runs.join(format!("run-{}", lane_process::git_run_id(Some(prefix))));
        std::fs::create_dir(&path).expect("cgroup");
        let child = Command::new("/bin/sleep")
            .arg("600")
            .spawn()
            .expect("sleep");
        std::fs::write(path.join("cgroup.procs"), child.id().to_string()).expect("join");
        (path, child)
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn start_binds_the_run_and_returns_out_only_after_exit_proof() {
        let lanes = Lanes::new(Some("true")).await;
        lanes
            .finalize_parked(true, FinalizeAt::Start)
            .await
            .release();
        lanes.lanes.settled("d1").await;

        let (state, slot_id, cgroup) = lanes.row("d1").await;
        assert_eq!(state, "returned");
        let claim = slot_id.split_once(':').expect("slot id").1.to_owned();
        assert!(
            cgroup
                .expect("sandbox identity")
                .ends_with(&format!("run-{claim}")),
            "the launch ran under the bound run id"
        );
        assert!(
            !lanes.owner_marker(&slot_id).exists(),
            "the slot is released after the exit proof"
        );
        let returns = lanes.link.returns.lock().clone();
        let [(upload, bytes)] = returns.as_slice() else {
            panic!("one return: {returns:?}");
        };
        assert!(*bytes > 0, "an out bundle was sent");
        let v1::bundle_chunk::Metadata::ReturnAttestation(att) = &upload.metadata else {
            panic!("expected an attestation");
        };
        assert_eq!(att.dispatched_sha, lanes.tip);
        assert_ne!(att.result_head_sha, lanes.tip);
        assert_eq!((att.owner_epoch, att.dispatch_fence), (1, 1));
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_lane_commit_in_its_own_tree_returns_out() {
        let lanes = Lanes::new(Some(
            "set -e; echo lane > a.txt; git -c user.name=l -c user.email=l@l commit -qam lane",
        ))
        .await;
        lanes.launch("d1", 1).await;
        lanes.lanes.settled("d1").await;
        let (state, _, _, detail, _) = lanes.settled_row("d1").await;
        assert_eq!(state, "returned", "{detail:?}");
        let returns = lanes.link.returns.lock().clone();
        let [(upload, bytes)] = returns.as_slice() else {
            panic!("one return: {returns:?}");
        };
        assert!(*bytes > 0, "an out bundle was sent");
        let v1::bundle_chunk::Metadata::ReturnAttestation(att) = &upload.metadata else {
            panic!("expected an attestation");
        };
        assert_eq!(att.dispatched_sha, lanes.tip);
        assert_ne!(
            att.result_head_sha, lanes.tip,
            "the lane's own commit is returned"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn settle_terminal_parks_at_the_exit_barrier_until_released() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        let barrier = lanes.lanes.hold_before_settle_terminal("d1");
        lanes.launch("d1", 1).await;
        cancel(&lanes.daemon, &peer_ctx(ORIGIN), "d1", 2)
            .await
            .expect("cancel");
        barrier.reached().await;
        assert_eq!(lanes.row("d1").await.0, "cancel_requested");
        assert!(
            outbox_ack(&lanes.daemon, "d1", 2).await.is_none(),
            "no exit notice while parked"
        );
        barrier.release();
        lanes.lanes.settled("d1").await;
        assert_eq!(lanes.row("d1").await.0, "cancelled");
        assert!(lanes.ack("d1", 2).await.exit_proven);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn the_sweep_tick_collects_a_staged_attempt_past_its_ttl() {
        let lanes = Lanes::new(None).await;
        let ttl = i64::try_from(quarantine::STAGED_ATTEMPT_TTL.as_millis()).expect("ttl");
        let staged_at = lanes.daemon.mesh().clock().now_ms() - ttl - 1;
        stage_attempt(&lanes.daemon, "d1", &lanes.tip, 1, staged_at).await;
        let mut progress = lanes.lanes.progress();
        let sweep = crate::mesh::host_keys::start(&lanes.daemon);
        let collected = async {
            loop {
                let done: Option<i64> = scalar(
                    &lanes.daemon,
                    "SELECT gc_done_at_ms FROM quarantine_attempts WHERE dispatch_id = 'd1'",
                )
                .await;
                if done.is_some() {
                    break;
                }
                progress.changed().await.expect("progress");
            }
        };
        tokio::time::timeout(Duration::from_secs(60), collected)
            .await
            .expect("the tick runs the staged-attempt GC");
        let mirror = test_host(&lanes.daemon)
            .expect("host")
            .layout
            .mirror(ORIGIN, "repo1")
            .expect("mirror");
        let probe = Command::new("git")
            .arg("-C")
            .arg(&mirror)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                "refs/akort/staging/d1/a1",
            ])
            .output()
            .expect("git");
        assert!(!probe.status.success(), "the staging ref is removed");
        lanes.daemon.shutdown();
        sweep.await.expect("sweep stops on shutdown");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn an_untouched_slot_returns_no_change() {
        let lanes = Lanes::new(Some("true")).await;
        lanes.stage("d1", 1).await;
        start(&lanes.daemon, &peer_ctx(ORIGIN), lanes.request("d1", 1))
            .await
            .expect("start");
        lanes.lanes.settled("d1").await;
        assert_eq!(lanes.row("d1").await.0, "no_change");
        let returns = lanes.link.returns.lock().clone();
        let [(upload, 0)] = returns.as_slice() else {
            panic!("one bundle-less return: {returns:?}");
        };
        assert!(upload.bundle.is_none());
        assert!(matches!(
            upload.metadata,
            v1::bundle_chunk::Metadata::NoChangeReturn(_)
        ));
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn start_is_refused_by_install_command_and_policy() {
        let fx = Fixture::new("akn7");
        std::fs::create_dir_all(fx.0.join("state")).expect("state");
        let bare = AkortDaemon::open(DaemonConfig::new(fx.0.join("state"))).expect("daemon");
        let lanes = Lanes::new(None).await;
        let request = lanes.request("d1", 1);
        let not_installed = start(&bare, &peer_ctx(ORIGIN), request.clone())
            .await
            .expect_err("not installed");
        assert_eq!(not_installed.code(), tonic::Code::FailedPrecondition);
        assert!(not_installed.message().contains("--mesh-lanes"));
        let no_command = start(&lanes.daemon, &peer_ctx(ORIGIN), request.clone())
            .await
            .expect_err("no command");
        assert!(no_command.message().contains(NO_LANE_COMMAND));

        let lanes = Lanes::new(Some("true")).await;
        lanes.stage("d1", 1).await;
        let foreign = start(&lanes.daemon, &peer_ctx(OTHER), lanes.request("d1", 1))
            .await
            .expect_err("origin outside the policy");
        assert_eq!(foreign.code(), tonic::Code::PermissionDenied);
        let unstaged = start(&lanes.daemon, &peer_ctx(ORIGIN), lanes.request("d2", 1))
            .await
            .expect_err("no staged bundle");
        assert_eq!(unstaged.code(), tonic::Code::FailedPrecondition);
        let rows: i64 = lanes
            .daemon
            .query_ledger(|sql| {
                Ok(sql.query_row("SELECT COUNT(*) FROM dispatch_worktrees", [], |r| r.get(0))?)
            })
            .await
            .expect("count");
        assert_eq!(rows, 0, "refusals write nothing");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn renew_and_cancel_prove_origin_fence_and_pin_then_ack_with_exit_proof() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        lanes.stage("d1", 3).await;
        let origin = peer_ctx(ORIGIN);
        start(&lanes.daemon, &origin, lanes.request("d1", 3))
            .await
            .expect("start");
        lanes.link.delivered.notified().await;
        let (state, slot_id, _) = lanes.row("d1").await;
        assert_eq!(state, "running");
        let marker = std::fs::read_to_string(lanes.owner_marker(&slot_id)).expect("marker");
        let claim = slot_id.split_once(':').expect("slot id").1;
        assert_eq!(
            marker.lines().nth(1),
            Some(claim),
            "bind_run recorded the run before it launched"
        );

        let deny = Err(tonic::Code::PermissionDenied);
        assert_eq!(
            code(renew(&lanes.daemon, &peer_ctx(OTHER), lanes.renewal("d1", 3)).await),
            deny,
            "a pinned non-origin peer"
        );
        assert_eq!(
            code(renew(&lanes.daemon, &origin, lanes.renewal("d1", 2)).await),
            deny,
            "a stale fence"
        );
        assert_eq!(
            code(start(&lanes.daemon, &origin, lanes.request("d1", 2)).await),
            deny,
            "a stale start replay"
        );
        renew(&lanes.daemon, &origin, lanes.renewal("d1", 3))
            .await
            .expect("renew");
        assert_eq!(
            code(cancel(&lanes.daemon, &origin, "d1", 2).await),
            deny,
            "a stale cancel"
        );

        assert_eq!(
            cancel(&lanes.daemon, &origin, "d1", 4)
                .await
                .expect("cancel"),
            Cancelled::Signalled
        );
        lanes.lanes.settled("d1").await;
        let ack = lanes.ack("d1", 4).await;
        assert!(ack.exit_proven);
        assert_eq!((ack.dispatch_fence, ack.owner_epoch), (4, 1));
        assert_eq!(lanes.row("d1").await.0, "cancelled");
        flush_outbox(&lanes.daemon).await;
        assert!(!lanes.owner_marker(&slot_id).exists());
        assert!(
            lanes.link.returns.lock().is_empty(),
            "a cancelled lane returns nothing"
        );
        let sent = lanes
            .link
            .messages
            .lock()
            .iter()
            .any(|(env, id, _)| env == ORIGIN && id == "cancel_ack:d1:4");
        assert!(sent, "the CancelAck went out under its deterministic id");
        // The link records a send before the writer marks the row `sent`; wait on the commit that does.
        let mut progress = lanes.lanes.progress();
        loop {
            let outbox: String = lanes
                .daemon
                .query_ledger(|sql| {
                    Ok(sql.query_row(
                        "SELECT state FROM peer_outbox WHERE message_id = 'cancel_ack:d1:4'",
                        [],
                        |r| r.get(0),
                    )?)
                })
                .await
                .expect("outbox row");
            if outbox == "sent" {
                break;
            }
            progress.changed().await.expect("progress");
        }
        assert_eq!(
            lanes
                .daemon
                .query_ledger(|sql| current_fence(sql, "d1"))
                .await
                .expect("fence"),
            Some((ORIGIN.to_owned(), 1, 4))
        );

        lanes
            .daemon
            .host(|tx| crate::mesh::revoke_peer_pin(tx, ORIGIN))
            .await
            .expect("host")
            .expect("revoke");
        assert_eq!(
            code(renew(&lanes.daemon, &origin, lanes.renewal("d1", 4)).await),
            deny,
            "a revoked pin"
        );
    }

    /// Lanes installed but not yet reconciled, on a daemon without a work root; needs no cgroup.
    fn unreconciled(link: &Arc<RecordingLink>) -> (Fixture, Arc<AkortDaemon>) {
        let fx = Fixture::new("akr7");
        std::fs::create_dir_all(fx.0.join("state")).expect("state");
        let daemon = AkortDaemon::open(DaemonConfig::new(fx.0.join("state"))).expect("daemon");
        let lanes = PeerLanes::new(
            AcceptPolicy::default(),
            Arc::new(ContainedAgentRunner {
                state_dir: daemon.state_dir().to_path_buf(),
            }),
            None,
            DEFAULT_LIMITS,
            link.clone(),
        );
        install(&daemon, Arc::new(lanes)).expect("install");
        (fx, daemon)
    }

    async fn outbox_state(daemon: &AkortDaemon, message_id: &str) -> String {
        let id = message_id.to_owned();
        daemon
            .query_ledger(move |sql| {
                Ok(sql.query_row(
                    "SELECT state FROM peer_outbox WHERE message_id = ?1",
                    params![id],
                    |r| r.get(0),
                )?)
            })
            .await
            .expect("outbox row")
    }

    /// Waits on `progress` until `message_id` is `sent`; the receiver predates the read, so no commit is missed.
    async fn until_sent(daemon: &AkortDaemon, lanes: &PeerLanes, message_id: &str) {
        let mut progress = lanes.progress();
        while outbox_state(daemon, message_id).await != "sent" {
            progress.changed().await.expect("progress");
        }
    }

    fn outbox_scope() -> ReturnScope {
        ReturnScope {
            dispatch_id: "d1".into(),
            owner_epoch: 1,
            dispatch_fence: 2,
            lane_id: String::new(),
            repo_id: String::new(),
            base_sha: String::new(),
            dispatched_sha: String::new(),
        }
    }

    #[tokio::test]
    async fn progress_changes_after_every_peer_lane_commit() {
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = unreconciled(&link);
        boot_reconcile(&daemon).await.expect("reconcile");
        let lanes = daemon.mesh().peer_lanes().expect("lanes");
        let mut progress = lanes.progress();
        progress.borrow_and_update();
        let payload =
            cancel_ack("d1", 2, 1, &ExitProof::NeverLaunched { at_ms: 5 }, None).expect("ack");
        enqueue_outbox(
            &daemon,
            ORIGIN,
            &cancel_ack_id("d1", 2),
            &outbox_scope(),
            &payload,
        )
        .await
        .expect("enqueue");
        assert!(
            progress.has_changed().expect("open"),
            "the enqueue commit bumps progress"
        );
    }

    #[tokio::test]
    async fn a_parked_heartbeat_never_delays_a_cancel_ack() {
        use std::sync::atomic::Ordering;
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = unreconciled(&link);
        boot_reconcile(&daemon).await.expect("reconcile");
        let lanes = daemon.mesh().peer_lanes().expect("lanes");
        link.park_heartbeats.store(true, Ordering::SeqCst);
        let beat = heartbeat_id("d1", 2, 1);
        let parked = tokio::spawn({
            let (daemon, lanes, beat) = (daemon.clone(), lanes.clone(), beat.clone());
            async move {
                let payload = v1::PeerPayload {
                    kind: Some(v1::peer_payload::Kind::DispatchHeartbeat(
                        v1::DispatchHeartbeat::default(),
                    )),
                };
                send_outbox(&daemon, &lanes, ORIGIN, &beat, &outbox_scope(), payload).await
            }
        });
        link.heartbeat_parked.notified().await;

        let ack_id = cancel_ack_id("d1", 2);
        let ack =
            cancel_ack("d1", 2, 1, &ExitProof::NeverLaunched { at_ms: 5 }, None).expect("ack");
        enqueue_outbox(&daemon, ORIGIN, &ack_id, &outbox_scope(), &ack)
            .await
            .expect("enqueue");
        tokio::time::timeout(Duration::from_secs(30), flush_outbox(&daemon))
            .await
            .expect("a parked heartbeat never delays the tick's flush");
        assert_eq!(outbox_state(&daemon, &ack_id).await, "sent");
        assert_eq!(outbox_state(&daemon, &beat).await, "pending");
        assert_eq!(
            link.attempts.load(Ordering::SeqCst),
            2,
            "the in-flight heartbeat is skipped, not sent twice"
        );
        parked.abort();
        let _ = parked.await;
        assert!(
            lanes.flushing.lock().is_empty(),
            "an aborted delivery leaves the in-flight set"
        );
    }

    #[tokio::test]
    async fn lane_rpcs_refuse_until_boot_reconcile_finishes() {
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = unreconciled(&link);
        let origin = peer_ctx(ORIGIN);
        let starting = v1::StartRemoteLaneRequest {
            dispatch_id: "d1".into(),
            ..Default::default()
        };
        let lease = daemon.mesh().clock().now_ms() + 60_000;
        let renewal = v1::RenewDispatchLeaseRequest {
            dispatch_id: "d1".into(),
            dispatch_fence: 1,
            lease_expires_at: canon::timestamp_from_ms(lease as u64).ok(),
            ..Default::default()
        };
        let unavailable = Err(tonic::Code::Unavailable);
        assert_eq!(
            code(start(&daemon, &origin, starting.clone()).await),
            unavailable
        );
        assert_eq!(
            code(renew(&daemon, &origin, renewal.clone()).await),
            unavailable
        );
        assert_eq!(code(cancel(&daemon, &origin, "d1", 1).await), unavailable);

        let report = boot_reconcile(&daemon).await.expect("reconcile");
        assert_eq!(report, ReconcileReport::default());
        let no_command = start(&daemon, &origin, starting)
            .await
            .expect_err("served, then refused for its own reason");
        assert!(no_command.message().contains(NO_LANE_COMMAND));
        assert_eq!(
            code(renew(&daemon, &origin, renewal).await),
            Err(tonic::Code::NotFound)
        );
    }

    #[tokio::test]
    async fn the_sweep_tick_redelivers_a_failed_send_exactly_once() {
        use std::sync::atomic::Ordering;
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = unreconciled(&link);
        boot_reconcile(&daemon).await.expect("reconcile");
        let lanes = daemon.mesh().peer_lanes().expect("lanes");
        let scope = ReturnScope {
            dispatch_id: "d1".into(),
            owner_epoch: 1,
            dispatch_fence: 2,
            lane_id: String::new(),
            repo_id: String::new(),
            base_sha: String::new(),
            dispatched_sha: String::new(),
        };
        let payload =
            cancel_ack("d1", 2, 1, &ExitProof::NeverLaunched { at_ms: 5 }, None).expect("ack");
        let id = cancel_ack_id("d1", 2);

        link.fail_deliveries.store(1, Ordering::SeqCst);
        let sent = send_outbox(&daemon, &lanes, ORIGIN, &id, &scope, payload).await;
        assert_eq!(code(sent), Err(tonic::Code::Unavailable));
        assert_eq!(outbox_state(&daemon, &id).await, "pending");

        let sweep = crate::mesh::host_keys::start(&daemon);
        link.delivered.notified().await;
        until_sent(&daemon, &lanes, &id).await;
        flush_outbox(&daemon).await;

        let deliveries = link
            .messages
            .lock()
            .iter()
            .filter(|(env, message, _)| env == ORIGIN && *message == id)
            .count();
        assert_eq!(deliveries, 1, "delivered exactly once");
        assert_eq!(
            link.attempts.load(Ordering::SeqCst),
            2,
            "one refused send, one redelivery, nothing after the row cleared"
        );
        daemon.shutdown();
        sweep.await.expect("sweep stops on shutdown");
    }

    #[tokio::test]
    async fn a_reconnecting_peer_receives_its_pending_outbox_exactly_once() {
        use std::sync::atomic::Ordering;
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = unreconciled(&link);
        boot_reconcile(&daemon).await.expect("reconcile");
        let lanes = daemon.mesh().peer_lanes().expect("lanes");
        let scope = ReturnScope {
            dispatch_id: "d1".into(),
            owner_epoch: 1,
            dispatch_fence: 2,
            lane_id: String::new(),
            repo_id: String::new(),
            base_sha: String::new(),
            dispatched_sha: String::new(),
        };
        let payload =
            cancel_ack("d1", 2, 1, &ExitProof::NeverLaunched { at_ms: 5 }, None).expect("ack");
        let id = cancel_ack_id("d1", 2);
        link.fail_deliveries.store(1, Ordering::SeqCst);
        let sent = send_outbox(&daemon, &lanes, ORIGIN, &id, &scope, payload).await;
        assert_eq!(
            code(sent),
            Err(tonic::Code::Unavailable),
            "the origin is offline"
        );
        assert_eq!(outbox_state(&daemon, &id).await, "pending");

        // The origin's session is admitted again: the router fires its connected hooks.
        daemon
            .mesh()
            .peer_router()
            .peer_connected(&peer_ctx(ORIGIN));
        link.delivered.notified().await;
        until_sent(&daemon, &lanes, &id).await;
        daemon
            .mesh()
            .peer_router()
            .peer_connected(&peer_ctx(ORIGIN));
        flush_outbox(&daemon).await;
        let deliveries = link
            .messages
            .lock()
            .iter()
            .filter(|(env, message, _)| env == ORIGIN && *message == id)
            .count();
        assert_eq!(deliveries, 1, "delivered exactly once");
        assert_eq!(link.attempts.load(Ordering::SeqCst), 2);
        daemon.shutdown();
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_crash_mid_run_is_settled_by_boot_reconcile_with_a_proven_exit() {
        let lanes = Lanes::new(Some("sleep 600 & exec sleep 600")).await;
        lanes.stage("d1", 1).await;
        start(&lanes.daemon, &peer_ctx(ORIGIN), lanes.request("d1", 1))
            .await
            .expect("start");
        lanes.link.delivered.notified().await;
        let (state, slot_id, cgroup) = lanes.row("d1").await;
        assert_eq!(state, "running");
        let cgroup = PathBuf::from(cgroup.expect("sandbox identity"));

        let lanes = lanes.reopen();
        assert!(
            cgroup.join("cgroup.procs").exists(),
            "the run outlived the daemon"
        );
        assert_eq!(
            code(renew(&lanes.daemon, &peer_ctx(ORIGIN), lanes.renewal("d1", 1)).await),
            Err(tonic::Code::Unavailable),
            "nothing is served before reconcile"
        );

        let report = boot_reconcile(&lanes.daemon).await.expect("reconcile");
        assert_eq!(report.settled, vec!["d1".to_owned()]);
        assert!(report.unproven.is_empty());
        assert_eq!(lanes.row("d1").await.0, "failed");
        let (proc_state, exited_at): (String, Option<i64>) = lanes
            .daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT sandbox_proc_state, sandbox_exited_at_ms FROM dispatch_worktrees WHERE dispatch_id = 'd1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .await
            .expect("identity");
        assert_eq!(proc_state, "exited");
        assert!(exited_at.is_some(), "the exit is proven and recorded");
        assert!(!cgroup.exists(), "the run cgroup emptied and was removed");
        assert!(
            !lanes.owner_marker(&slot_id).exists(),
            "the slot is released against the proof"
        );
        assert_eq!(
            code(renew(&lanes.daemon, &peer_ctx(ORIGIN), lanes.renewal("d1", 1)).await),
            Err(tonic::Code::FailedPrecondition)
        );
    }

    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    #[tokio::test]
    async fn a_return_finalized_before_a_crash_is_resent_once_by_reconcile() {
        let lanes = Lanes::new(Some("true")).await;
        lanes
            .link
            .hold_returns
            .store(1, std::sync::atomic::Ordering::SeqCst);
        lanes
            .finalize_parked(true, FinalizeAt::Start)
            .await
            .release();
        lanes.link.return_started.notified().await;
        let (state, slot_id, _) = lanes.row("d1").await;
        assert_eq!(
            state, "returning",
            "the out bundle is finalized and in flight"
        );
        assert!(lanes.link.returns.lock().is_empty());

        let lanes = lanes.reopen();
        let report = boot_reconcile(&lanes.daemon).await.expect("reconcile");
        assert_eq!(report.settled, vec!["d1".to_owned()]);
        lanes.lanes.settled("d1").await;
        assert_eq!(
            lanes.row("d1").await.0,
            "returned",
            "finished work is delivered, not failed"
        );
        let returns = lanes.link.returns.lock();
        assert_eq!(
            returns.len(),
            1,
            "the persisted return is delivered exactly once"
        );
        assert!(returns[0].1 > 0, "with its out bundle");
        assert!(matches!(
            returns[0].0.metadata,
            v1::bundle_chunk::Metadata::ReturnAttestation(_)
        ));
        drop(returns);
        assert!(
            !lanes.owner_marker(&slot_id).exists(),
            "the slot is released only after the resend, against the exit proof"
        );
    }

    async fn yield_a_while() {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
    }

    /// A staged `peer_receive` attempt `a1` bound to `(ORIGIN, repo1, epoch 1, fence)`, staged at `staged_at_ms`
    /// under ORIGIN's pin key `[1; 32]`.
    async fn stage_attempt(
        daemon: &Arc<AkortDaemon>,
        dispatch_id: &str,
        tip: &str,
        fence: u64,
        staged_at_ms: i64,
    ) {
        let (id, tip) = (dispatch_id.to_owned(), tip.to_owned());
        let in_ref = super::bundle::dispatch_in_ref(dispatch_id);
        write(daemon, move |sql, _| {
            sql.execute(
                "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state, tip_sha,
                   origin_env_id, repo_id, owner_epoch, dispatch_fence, ref_name, staged_at_ms, gc_due_at_ms,
                   pin_ed25519)
                 VALUES (?1, 'a1', 'peer_receive', 'staged', ?2, ?3, 'repo1', 1, ?4, ?5, ?6, ?6, ?7)",
                params![id, tip, ORIGIN, fence as i64, in_ref, staged_at_ms, [1u8; 32].to_vec()],
            )
            .map_err(internal)
        })
        .await
        .expect("staged");
    }

    async fn outbox_ack(
        daemon: &Arc<AkortDaemon>,
        dispatch_id: &str,
        fence: u64,
    ) -> Option<v1::CancelAck> {
        use prost::Message;
        let id = cancel_ack_id(dispatch_id, fence);
        let bytes: Option<Vec<u8>> = daemon
            .query_ledger(move |sql| {
                Ok(sql
                    .query_row(
                        "SELECT payload FROM peer_outbox WHERE message_id = ?1",
                        params![id],
                        |r| r.get(0),
                    )
                    .optional()?)
            })
            .await
            .expect("outbox");
        let payload = v1::PeerPayload::decode(bytes?.as_slice()).expect("payload");
        match payload.kind {
            Some(v1::peer_payload::Kind::CancelAck(ack)) => Some(ack),
            other => panic!("expected a CancelAck, got {other:?}"),
        }
    }

    fn acked_ms(ack: &v1::CancelAck) -> i64 {
        let at = canon::timestamp_ms(ack.acked_at.as_ref().expect("acked_at")).expect("ms");
        i64::try_from(at).expect("ms")
    }

    /// Ready lanes (no cgroup needed) with both peers pinned.
    async fn ready(link: &Arc<RecordingLink>) -> (Fixture, Arc<AkortDaemon>) {
        let (fx, daemon) = unreconciled(link);
        daemon
            .host(|tx| {
                for (env, key) in [(ORIGIN, 1u8), (OTHER, 2u8)] {
                    let pin = PeerPin {
                        env_id: env.into(),
                        ed25519_pub: [key; 32],
                        noise_x25519_pub: [key; 32],
                        sealing_x25519_pub: [key; 32],
                        revoked: false,
                    };
                    crate::mesh::pin_peer(tx, &pin, 1)?;
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("pins");
        boot_reconcile(&daemon).await.expect("reconcile");
        (fx, daemon)
    }

    fn admission(dispatch_id: &str, tip: &str, fence: u64) -> v1::StartRemoteLaneRequest {
        v1::StartRemoteLaneRequest {
            dispatch_id: dispatch_id.into(),
            lane_id: "lane-1".into(),
            repo_id: "repo1".into(),
            attempt_id: "a1".into(),
            staging_ref: format!("refs/akort/staging/{dispatch_id}/a1"),
            tip_sha: tip.into(),
            owner_epoch: 1,
            dispatch_fence: fence,
            trust_profile: "trusted".into(),
            ..Default::default()
        }
    }

    async fn try_admit(
        daemon: &Arc<AkortDaemon>,
        origin: &str,
        request: v1::StartRemoteLaneRequest,
    ) -> Result<Admitted, Status> {
        let (origin, clock) = (origin.to_owned(), daemon.mesh().clock().clone());
        let lease = clock.now_ms() + 600_000;
        write(daemon, move |sql, _| {
            admit(
                sql,
                clock.now_ms(),
                &origin,
                &request,
                lease,
                &AcceptPolicy::default(),
            )
        })
        .await
    }

    async fn scalar<T: rusqlite::types::FromSql + Send + 'static>(
        daemon: &Arc<AkortDaemon>,
        query: &'static str,
    ) -> T {
        daemon
            .query_ledger(move |sql| Ok(sql.query_row(query, [], |r| r.get(0))?))
            .await
            .expect(query)
    }

    #[tokio::test]
    async fn start_requires_the_staged_attempts_exact_origin_epoch_fence_and_ref() {
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = ready(&link).await;
        let tip = "a".repeat(40);
        let now = daemon.mesh().clock().now_ms();
        stage_attempt(&daemon, "d1", &tip, 2, now).await;
        let exact = admission("d1", &tip, 2);
        let edits: [fn(&mut v1::StartRemoteLaneRequest); 4] = [
            |r| r.owner_epoch = 2,
            |r| r.dispatch_fence = 3,
            |r| r.repo_id = "repo2".into(),
            |r| r.staging_ref = "refs/akort/staging/d1/other".into(),
        ];
        assert!(
            try_admit(&daemon, OTHER, exact.clone()).await.is_err(),
            "another pinned origin"
        );
        for edit in edits {
            let mut request = exact.clone();
            edit(&mut request);
            assert!(
                try_admit(&daemon, ORIGIN, request.clone()).await.is_err(),
                "{request:?}"
            );
        }
        let rows: i64 = scalar(&daemon, "SELECT COUNT(*) FROM dispatch_worktrees").await;
        let pinned: Option<i64> =
            scalar(&daemon, "SELECT pinned_at_ms FROM quarantine_attempts").await;
        assert_eq!((rows, pinned), (0, None), "refusals write nothing");

        assert_eq!(
            try_admit(&daemon, ORIGIN, exact.clone())
                .await
                .expect("exact"),
            Admitted::New
        );
        let pinned: Option<i64> =
            scalar(&daemon, "SELECT pinned_at_ms FROM quarantine_attempts").await;
        assert!(pinned.is_some(), "admission pins the attempt");
        assert_eq!(
            try_admit(&daemon, ORIGIN, exact).await.expect("replay"),
            Admitted::Existing
        );
    }

    #[tokio::test]
    async fn start_on_an_attempt_past_ttl_is_refused_for_a_new_admission() {
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = ready(&link).await;
        let tip = "a".repeat(40);
        let now = daemon.mesh().clock().now_ms();
        let ttl = i64::try_from(quarantine::STAGED_ATTEMPT_TTL.as_millis()).expect("ttl");
        stage_attempt(&daemon, "d1", &tip, 2, now - ttl - 1).await;
        let refused = try_admit(&daemon, ORIGIN, admission("d1", &tip, 2)).await;
        assert_eq!(code(refused), Err(tonic::Code::FailedPrecondition));
        let rows: i64 = scalar(&daemon, "SELECT COUNT(*) FROM dispatch_worktrees").await;
        assert_eq!(rows, 0);

        stage_attempt(&daemon, "d2", &tip, 2, now).await;
        assert_eq!(
            try_admit(&daemon, ORIGIN, admission("d2", &tip, 2))
                .await
                .expect("fresh"),
            Admitted::New
        );
        write(&daemon, move |sql, _| {
            sql.execute(
                "UPDATE quarantine_attempts SET staged_at_ms = ?1 WHERE dispatch_id = 'd2'",
                params![now - ttl - 1],
            )
            .map_err(internal)
        })
        .await
        .expect("age");
        assert_eq!(
            try_admit(&daemon, ORIGIN, admission("d2", &tip, 2))
                .await
                .expect("an exact replay is not a new admission"),
            Admitted::Existing
        );
    }

    #[tokio::test]
    async fn cancel_before_start_acks_only_for_an_exact_fence_staged_attempt() {
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = ready(&link).await;
        let tip = "a".repeat(40);
        let now = daemon.mesh().clock().now_ms();
        stage_attempt(&daemon, "d1", &tip, 2, now).await;
        let origin = peer_ctx(ORIGIN);
        assert_eq!(
            cancel(&daemon, &origin, "d1", 1).await.expect("cancel"),
            Cancelled::Tombstoned(1)
        );
        assert_eq!(outbox_ack(&daemon, "d1", 1).await, None);
        let Cancelled::Acked(ack) = cancel(&daemon, &origin, "d1", 2).await.expect("cancel") else {
            panic!("an exact-fence staged attempt is acked");
        };
        assert!(ack.exit_proven);
        assert_eq!((ack.dispatch_fence, ack.owner_epoch), (2, 1));
        assert_eq!(outbox_ack(&daemon, "d1", 2).await, Some(ack));
        let tombstone: (String, i64) = daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT origin_env_id, dispatch_fence FROM dispatch_tombstones WHERE dispatch_id = 'd1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .await
            .expect("tombstone");
        assert_eq!(tombstone, (ORIGIN.to_owned(), 2));
        assert_eq!(
            code(try_admit(&daemon, ORIGIN, admission("d1", &tip, 2)).await),
            Err(tonic::Code::PermissionDenied),
            "the tombstone refuses the late Start"
        );
    }

    #[tokio::test]
    async fn cancel_without_a_staged_attempt_answers_a_tombstone_receipt() {
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = ready(&link).await;
        let origin = peer_ctx(ORIGIN);
        let outcome = cancel(&daemon, &origin, "d9", 5).await.expect("cancel");
        assert_eq!(outcome, Cancelled::Tombstoned(5));
        let receipt = cancel_receipt(None, ORIGIN, "d9", &outcome);
        assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
        assert_eq!(
            receipt.result,
            Some(v1::Ref {
                kind: "dispatch_tombstones".into(),
                id: "d9".into(),
                revision: 5,
                environment_id: ORIGIN.into(),
            })
        );
        assert_eq!(
            cancel(&daemon, &origin, "d9", 7).await.expect("cancel"),
            Cancelled::Tombstoned(7)
        );
        let fence: i64 = scalar(
            &daemon,
            "SELECT dispatch_fence FROM dispatch_tombstones WHERE dispatch_id = 'd9'",
        )
        .await;
        let acks: i64 = scalar(&daemon, "SELECT COUNT(*) FROM peer_outbox").await;
        assert_eq!((fence, acks), (7, 0));
    }

    #[tokio::test]
    async fn a_foreign_tombstone_is_never_updated_and_answers_permission_denied() {
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = ready(&link).await;
        assert_eq!(
            cancel(&daemon, &peer_ctx(ORIGIN), "d9", 3)
                .await
                .expect("cancel"),
            Cancelled::Tombstoned(3)
        );
        assert_eq!(
            code(cancel(&daemon, &peer_ctx(OTHER), "d9", 9).await),
            Err(tonic::Code::PermissionDenied)
        );
        let row: (String, i64) = daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT origin_env_id, dispatch_fence FROM dispatch_tombstones WHERE dispatch_id = 'd9'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .await
            .expect("tombstone");
        assert_eq!(row, (ORIGIN.to_owned(), 3), "never updated");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn cancel_waits_for_the_gate_byte_or_prevents_it() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        let barrier = lanes.lane_last_wait().await;
        let point = Point::LaneProcessAfterSpawnBeforeGate;
        let written = lanes
            .live("d1")
            .written
            .lock()
            .clone()
            .expect("the running record committed under G3");
        assert!(!written.load(Ordering::SeqCst));
        let cancelling = {
            let (daemon, written) = (lanes.daemon.clone(), written.clone());
            tokio::spawn(async move {
                let outcome = cancel(&daemon, &peer_ctx(ORIGIN), "d1", 2).await;
                (outcome, written.load(Ordering::SeqCst))
            })
        };
        yield_a_while().await;
        assert!(!cancelling.is_finished(), "the cancel waits for G3");
        barrier.release();
        let (outcome, written_at_commit) = cancelling.await.expect("join");
        assert_eq!(outcome.expect("cancel"), Cancelled::Signalled);
        assert!(
            written_at_commit,
            "the byte was written before the cancel committed"
        );
        lanes.lanes.settled("d1").await;
        let (state, proc_state, exited_at, _, _) = lanes.settled_row("d1").await;
        assert_eq!(
            (state.as_str(), proc_state.as_deref()),
            ("cancelled", Some("exited"))
        );
        let ack = lanes.ack("d1", 2).await;
        assert!(ack.exit_proven);
        assert_eq!(Some(acked_ms(&ack)), exited_at, "a Run proof");
        lanes.daemon.mesh().failpoints().clear(point);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn cancel_before_the_gate_record_means_no_byte() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        let hold = lanes.hold_record(ProcState::Gated, true);
        lanes.launch("d1", 1).await;
        hold.reached().await;
        let live = lanes.live("d1");
        assert_eq!(
            cancel(&lanes.daemon, &peer_ctx(ORIGIN), "d1", 2)
                .await
                .expect("the cancel takes G3 first"),
            Cancelled::Signalled
        );
        hold.release();
        lanes.lanes.settled("d1").await;
        assert!(
            live.written.lock().is_none(),
            "the running record matched no row, so no permit and no byte"
        );
        let (state, proc_state, exited_at, _, _) = lanes.settled_row("d1").await;
        assert_eq!(
            (state.as_str(), proc_state.as_deref()),
            ("cancelled", Some("exited"))
        );
        let ack = lanes.ack("d1", 2).await;
        assert!(ack.exit_proven);
        assert_eq!(
            Some(acked_ms(&ack)),
            exited_at,
            "a Run proof, not NeverLaunched"
        );
        let cgroup = lanes.row("d1").await.2.expect("identity");
        assert!(!Path::new(&cgroup).exists(), "proven empty and removed");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn lease_expiry_at_the_last_wait_never_execs_the_lane() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        let barrier = lanes.lane_last_wait().await;
        let point = Point::LaneProcessAfterSpawnBeforeGate;
        let written = lanes.live("d1").written.lock().clone().expect("permit");
        lanes.advance_past(lanes.lease("d1").await);
        barrier.release();
        lanes.lanes.settled("d1").await;
        assert!(
            !written.load(Ordering::SeqCst),
            "the decisive check aborted"
        );
        let (state, proc_state, exited_at, detail, upload) = lanes.settled_row("d1").await;
        assert_eq!(
            (state.as_str(), proc_state.as_deref(), upload),
            ("failed", Some("exited"), false)
        );
        assert!(detail.is_some());
        let notice = lanes.ack("d1", 1).await;
        assert!(notice.exit_proven);
        assert_eq!(Some(acked_ms(&notice)), exited_at);
        lanes.daemon.mesh().failpoints().clear(point);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_failed_launch_settles_failed_with_a_notice_after_proof() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        let hold = lanes.hold_record(ProcState::Gated, true);
        lanes.launch("d1", 1).await;
        hold.reached().await;
        let slot_id = lanes.row("d1").await.1;
        write(&lanes.daemon, |sql, _| {
            sql.execute(
                "UPDATE dispatch_worktrees SET lease_expires_at = 1 WHERE dispatch_id = 'd1'",
                [],
            )
            .map_err(internal)
        })
        .await
        .expect("lapse the lease");
        hold.release();
        lanes.lanes.settled("d1").await;
        let (state, proc_state, exited_at, detail, _) = lanes.settled_row("d1").await;
        assert_eq!(
            (state.as_str(), proc_state.as_deref()),
            ("failed", Some("exited"))
        );
        assert!(detail.is_some());
        let notice = lanes.ack("d1", 1).await;
        assert!(notice.exit_proven);
        assert_eq!(Some(acked_ms(&notice)), exited_at);
        assert!(
            !lanes.owner_marker(&slot_id).exists(),
            "released after the notice"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn cancel_racing_launch_acks_a_run_proof() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        let hold = lanes.hold_record(ProcState::Spawning, true);
        lanes.launch("d1", 1).await;
        hold.reached().await;
        let slot_id = lanes.row("d1").await.1;
        assert_eq!(
            cancel(&lanes.daemon, &peer_ctx(ORIGIN), "d1", 2)
                .await
                .expect("cancel"),
            Cancelled::Signalled
        );
        hold.release();
        lanes.lanes.settled("d1").await;
        let (state, proc_state, exited_at, _, _) = lanes.settled_row("d1").await;
        assert_eq!(
            (state.as_str(), proc_state.as_deref()),
            ("cancelled", Some("exited"))
        );
        let ack = lanes.ack("d1", 2).await;
        assert!(ack.exit_proven);
        assert_eq!(Some(acked_ms(&ack)), exited_at);
        assert!(!lanes.owner_marker(&slot_id).exists());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn cancel_before_any_identity_settles_with_a_durable_never_launched_proof() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        let hold = lanes.hold_record(ProcState::Spawning, false);
        lanes.launch("d1", 1).await;
        hold.reached().await;
        let slot_id = lanes.row("d1").await.1;
        assert!(lanes.owner_marker(&slot_id).exists(), "bound before launch");
        assert_eq!(
            cancel(&lanes.daemon, &peer_ctx(ORIGIN), "d1", 2)
                .await
                .expect("cancel"),
            Cancelled::Signalled
        );
        hold.release();
        lanes.lanes.settled("d1").await;
        let (state, proc_state, exited_at, _, _) = lanes.settled_row("d1").await;
        assert_eq!(
            (state.as_str(), proc_state, exited_at),
            ("cancelled", None, None)
        );
        let ack = lanes.ack("d1", 2).await;
        assert!(ack.exit_proven);
        assert!(
            !lanes.owner_marker(&slot_id).exists(),
            "release_stranded freed the bound claim"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_start_after_revoke_and_re_pair_under_a_new_key_never_admits_the_old_staged_attempt()
    {
        let lanes = Lanes::new(Some("true")).await;
        lanes.stage("d1", 1).await;
        lanes
            .daemon
            .host(|tx| {
                crate::mesh::revoke_peer_pin(tx, ORIGIN)?;
                let pin = PeerPin {
                    env_id: ORIGIN.into(),
                    ed25519_pub: [3; 32],
                    noise_x25519_pub: [3; 32],
                    sealing_x25519_pub: [3; 32],
                    revoked: false,
                };
                crate::mesh::pin_peer(tx, &pin, 2)
            })
            .await
            .expect("host")
            .expect("re-pair");
        let refused = start(&lanes.daemon, &peer_ctx(ORIGIN), lanes.request("d1", 1))
            .await
            .expect_err("staged under the revoked key");
        assert_eq!(
            refused.code(),
            tonic::Code::FailedPrecondition,
            "{refused:?}"
        );
        let rows: i64 = scalar(&lanes.daemon, "SELECT COUNT(*) FROM dispatch_worktrees").await;
        let pinned: Option<i64> = scalar(
            &lanes.daemon,
            "SELECT pinned_at_ms FROM quarantine_attempts",
        )
        .await;
        assert_eq!(
            (rows, pinned),
            (0, None),
            "no lane row, so no lane launched"
        );
        assert!(lanes.lanes.live.lock().is_empty(), "no live lane");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_re_pair_between_admit_and_launch_settles_the_acknowledged_start_never_launched() {
        let lanes = Lanes::new(Some("true")).await;
        lanes.stage("d1", 1).await;
        let parked = lanes.lanes.hold_before_reserve_launch("d1");
        start(&lanes.daemon, &peer_ctx(ORIGIN), lanes.request("d1", 1))
            .await
            .expect("the Start is admitted and acknowledged");
        parked.reached().await;
        assert_eq!(lanes.row("d1").await.0, "starting");
        lanes
            .daemon
            .host(|tx| {
                crate::mesh::revoke_peer_pin(tx, ORIGIN)?;
                let pin = PeerPin {
                    env_id: ORIGIN.into(),
                    ed25519_pub: [3; 32],
                    noise_x25519_pub: [3; 32],
                    sealing_x25519_pub: [3; 32],
                    revoked: false,
                };
                crate::mesh::pin_peer(tx, &pin, 2)
            })
            .await
            .expect("host")
            .expect("re-pair under a new key");
        parked.release();
        settled_within(&lanes, "d1").await;
        let (state, proc_state, _, detail, _) = lanes.settled_row("d1").await;
        assert_eq!(
            (state.as_str(), proc_state),
            ("failed", None),
            "the refused reservation settles terminal with nothing launched: {detail:?}"
        );
        assert!(lanes.row("d1").await.2.is_none(), "no lane cgroup");
        let notice = lanes.ack("d1", 1).await;
        assert!(notice.exit_proven, "the origin gets an E3 exit notice");
        assert_eq!(
            (notice.dispatch_fence, notice.owner_epoch, notice.exit_code),
            (1, 1, None),
            "{notice:?}"
        );
        assert!(
            lanes.slot_released_at("d1").await.is_some(),
            "no slot was ever claimed"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_start_rpc_dropped_before_admit_still_admits_and_settles() {
        let lanes = Lanes::new(Some("true")).await;
        let point = Point::PeerLaneAfterExecReserve;
        let barrier = lanes.daemon.mesh().failpoints().barrier(point);
        lanes.stage("d1", 1).await;
        {
            let ctx = peer_ctx(ORIGIN);
            let mut rpc = Box::pin(start(&lanes.daemon, &ctx, lanes.request("d1", 1)));
            tokio::select! {
                biased;
                _ = &mut rpc => panic!("the Start RPC answered before its admit committed"),
                () = std::future::ready(()) => {}
            }
        }
        tokio::time::timeout(Duration::from_secs(60), barrier.reached())
            .await
            .expect("the launch task admitted and reserved without the RPC");
        barrier.release();
        lanes.lanes.settled("d1").await;
        assert_eq!(lanes.row("d1").await.0, "no_change");
        lanes.daemon.mesh().failpoints().clear(point);
    }

    /// Attaches a long command `command_id` to the running `d1` and returns once it is up.
    async fn attach_command(
        lanes: &Lanes,
        command_id: &str,
    ) -> tokio::task::JoinHandle<Result<(), Status>> {
        let slot = lanes.row("d1").await.1;
        let id = command_id.to_owned();
        write(&lanes.daemon, move |sql, _| {
            sql.execute(
                "INSERT INTO remote_commands (command_id, mission_id, lane_id, peer_env_id, owner_epoch,
                   dispatch_fence, lease_id, lease_fence, state, updated_cursor, dispatch_id, slot_claim)
                 VALUES (?1, '', 'lane-1', ?2, 1, 1, 'lease-d1', 1, 'running', 0, 'd1', ?3)",
                params![id, ORIGIN, slot],
            )
            .map_err(internal)
        })
        .await
        .expect("command row");
        let worktree = lanes.fx.0.join(format!("cmd-{command_id}"));
        std::fs::create_dir_all(&worktree).expect("worktree");
        let fifo = worktree.join("up.fifo");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo")
                .success()
        );
        let sock_dir =
            ensure_agent_socket_dir(lanes.daemon.state_dir(), "cmd-t").expect("sock dir");
        let sandbox = WorkerSandboxSpec::new("cmd-t", &worktree, &sock_dir);
        let request = v1::RunRemoteCommandRequest {
            command_id: command_id.into(),
            dispatch_id: "d1".into(),
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("echo up > {}; exec sleep 600", fifo.display()),
            ],
            ..Default::default()
        };
        let attached = super::super::remote_command::attach(&lanes.daemon, "d1");
        let launcher = lane_process::test_launcher(lanes.daemon.mesh(), crate::SHIM_ENTRY);
        let daemon = lanes.daemon.clone();
        let limits = lanes.lanes.limits;
        let run = tokio::spawn(async move {
            let _attached = attached;
            super::super::remote_command::run_attached(
                &daemon, &launcher, sandbox, &limits, request,
            )
            .await
        });
        let up = tokio::task::spawn_blocking(move || std::fs::read_to_string(fifo))
            .await
            .expect("join")
            .expect("fifo");
        assert_eq!(up.trim(), "up");
        run
    }

    /// Ends the lane run on its own (its cgroup emptied by the test, not by the driver) and waits for `returning`.
    async fn end_lane_naturally(lanes: &Lanes) {
        let mut closed = lanes.live("d1").admission_closed.subscribe();
        let cgroup = lanes.row("d1").await.2.expect("identity");
        lane_process::RunCgroup::at(Path::new(&cgroup))
            .expect("cgroup")
            .kill()
            .expect("kill");
        let _ = closed.wait_for(|closed| *closed).await;
        assert_eq!(lanes.row("d1").await.0, "returning");
    }

    async fn command_exited_at(lanes: &Lanes, command_id: &str) -> Option<i64> {
        let id = command_id.to_owned();
        lanes
            .daemon
            .query_ledger(move |sql| {
                Ok(sql.query_row(
                    "SELECT sandbox_exited_at_ms FROM remote_commands WHERE command_id = ?1",
                    params![id],
                    |r| r.get(0),
                )?)
            })
            .await
            .expect("command row")
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn lease_expiry_during_a_natural_command_drain_stops_kills_and_expires() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        lanes.launch("d1", 1).await;
        lanes.link.delivered.notified().await;
        let command = attach_command(&lanes, "c-drain-l").await;
        end_lane_naturally(&lanes).await;
        let lane_exited = lanes.settled_row("d1").await.2.expect("lane exit");

        lanes.advance_past(lanes.lease("d1").await);
        lanes.lanes.settled("d1").await;
        let _ = command.await.expect("join");
        let (state, _, _, _, upload) = lanes.settled_row("d1").await;
        assert_eq!((state.as_str(), upload), ("expired", false));
        let command_exit = command_exited_at(&lanes, "c-drain-l")
            .await
            .expect("the command's exit is proven");
        assert!(command_exit >= lane_exited);
        let notice = lanes.ack("d1", 1).await;
        assert!(notice.exit_proven);
        assert_eq!(
            acked_ms(&notice),
            command_exit,
            "acked at the command's exit"
        );
        super::super::remote_command::forget("c-drain-l");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_renewal_during_a_natural_drain_extends_the_lease() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        lanes.launch("d1", 1).await;
        lanes.link.delivered.notified().await;
        let command = attach_command(&lanes, "c-drain-r").await;
        end_lane_naturally(&lanes).await;
        let old = lanes.lease("d1").await;
        renew(&lanes.daemon, &peer_ctx(ORIGIN), lanes.renewal("d1", 1))
            .await
            .expect("a draining lane is renewable");
        let renewed = lanes.lease("d1").await;
        assert!(renewed > old);

        lanes.advance_past(old);
        yield_a_while().await;
        assert_eq!(lanes.row("d1").await.0, "returning", "still draining");
        lanes.advance_past(renewed);
        lanes.lanes.settled("d1").await;
        let _ = command.await.expect("join");
        assert_eq!(lanes.row("d1").await.0, "expired");
        super::super::remote_command::forget("c-drain-r");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_committed_renewal_beats_the_old_deadline_without_a_watch_update() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        lanes.launch("d1", 1).await;
        lanes.link.delivered.notified().await;
        let old = lanes.lease("d1").await;
        let renewed = old + 600_000;
        write(&lanes.daemon, move |sql, _| {
            sql.execute(
                "UPDATE dispatch_worktrees SET lease_expires_at = ?1 WHERE dispatch_id = 'd1'",
                params![renewed],
            )
            .map_err(internal)
        })
        .await
        .expect("renewal committed without touching the watch");
        let mut lease = lanes.live("d1").lease.subscribe();
        lanes.advance_past(old);
        tokio::time::timeout(Duration::from_secs(60), lease.wait_for(|at| *at == renewed))
            .await
            .expect("the timer re-armed from the committed lease")
            .expect("watch");
        assert_eq!(lanes.row("d1").await.0, "running");

        lanes.advance_past(renewed);
        lanes.lanes.settled("d1").await;
        assert_eq!(lanes.row("d1").await.0, "expired");
        assert!(lanes.ack("d1", 1).await.exit_proven);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_renewal_after_expiry_is_refused_and_the_watchdog_stops_the_lane() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        lanes.launch("d1", 1).await;
        lanes.link.delivered.notified().await;
        let gate = lanes.lanes.dispatch_gate("d1");
        let held = gate.clone().lock_owned().await;
        lanes.advance_past(lanes.lease("d1").await);
        let renewing = {
            let (daemon, request) = (lanes.daemon.clone(), lanes.renewal("d1", 1));
            tokio::spawn(async move { renew(&daemon, &peer_ctx(ORIGIN), request).await })
        };
        yield_a_while().await;
        drop(held);
        assert_eq!(
            code(renewing.await.expect("join")),
            Err(tonic::Code::FailedPrecondition)
        );
        lanes.lanes.settled("d1").await;
        assert_eq!(lanes.row("d1").await.0, "expired");
        assert!(lanes.ack("d1", 1).await.exit_proven);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn an_unavailable_origin_keeps_the_return_pending_past_any_retry_count() {
        let lanes = Lanes::new(Some("true")).await;
        lanes
            .link
            .script_returns((0..8).map(|_| Err(Status::unavailable("origin offline"))));
        lanes.launch("d1", 1).await;
        lanes.advance_pending(8).await;
        lanes.lanes.settled("d1").await;
        assert_eq!(lanes.row("d1").await.0, "no_change");
        let attempts = lanes.link.return_attempts.lock().clone();
        assert_eq!(attempts.len(), 9, "eight refusals, then the accepted send");
        assert!(
            attempts.iter().all(|upload| *upload == attempts[0]),
            "every attempt resends the committed return"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_bare_permission_denied_keeps_the_return_pending() {
        let lanes = Lanes::new(Some("true")).await;
        lanes
            .link
            .script_returns([Err(Status::permission_denied("pre-handler refusal"))]);
        lanes.launch("d1", 1).await;
        lanes.advance_pending(1).await;
        lanes.lanes.settled("d1").await;
        assert_eq!(lanes.row("d1").await.0, "no_change");
        assert_eq!(lanes.link.return_attempts.lock().len(), 2);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn only_an_explicit_refusal_receipt_fails_the_return() {
        let lanes = Lanes::new(Some("true")).await;
        lanes.link.script_returns([
            Err(Status::internal("origin crashed mid-accept")),
            Err(Status::unavailable("origin offline")),
            Ok(refusal()),
        ]);
        lanes.launch("d1", 1).await;
        lanes.advance_pending(2).await;
        lanes.lanes.settled("d1").await;
        let slot_id = lanes.row("d1").await.1;
        let (state, _, _, detail, upload) = lanes.settled_row("d1").await;
        assert_eq!((state.as_str(), upload), ("failed", true));
        assert!(detail.expect("detail").contains("refused"));
        assert_eq!(lanes.link.return_attempts.lock().len(), 3);
        lanes.assert_slot_freed(&slot_id).await;
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn the_origins_late_return_refusal_settles_the_lane_and_frees_the_slot() {
        use crate::mesh::dispatch::{ReturnRefusal, refusal_answer};
        let lanes = Lanes::new(Some("true")).await;
        let late = refusal_answer("d1", ReturnRefusal::Late("stale fence or owner epoch"));
        lanes.link.script_returns([late]);
        lanes.launch("d1", 1).await;
        lanes.lanes.settled("d1").await;
        let slot_id = lanes.row("d1").await.1;
        let (state, _, _, detail, upload) = lanes.settled_row("d1").await;
        assert_eq!((state.as_str(), upload), ("failed", true));
        assert!(detail.expect("detail").contains("refused"));
        assert_eq!(
            lanes.link.return_attempts.lock().len(),
            1,
            "a definitive refusal is not retried"
        );
        lanes.assert_slot_freed(&slot_id).await;
    }

    #[tokio::test]
    async fn the_outbox_only_ever_sends_the_stored_payload() {
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = unreconciled(&link);
        boot_reconcile(&daemon).await.expect("reconcile");
        let lanes = daemon.mesh().peer_lanes().expect("lanes");
        let scope = ReturnScope {
            dispatch_id: "d1".into(),
            owner_epoch: 1,
            dispatch_fence: 2,
            lane_id: String::new(),
            repo_id: String::new(),
            base_sha: String::new(),
            dispatched_sha: String::new(),
        };
        let id = cancel_ack_id("d1", 2);
        let stored =
            cancel_ack("d1", 2, 1, &ExitProof::NeverLaunched { at_ms: 5 }, None).expect("ack");
        let rebuilt =
            cancel_ack("d1", 2, 1, &ExitProof::NeverLaunched { at_ms: 9 }, Some(1)).expect("ack");
        link.fail_deliveries
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let first = send_outbox(&daemon, &lanes, ORIGIN, &id, &scope, stored.clone()).await;
        assert_eq!(code(first), Err(tonic::Code::Unavailable));
        send_outbox(&daemon, &lanes, ORIGIN, &id, &scope, rebuilt)
            .await
            .expect("resend");
        flush_outbox(&daemon).await;
        let sent: Vec<v1::PeerPayload> = link
            .messages
            .lock()
            .iter()
            .filter(|(_, message, _)| *message == id)
            .map(|(_, _, payload)| payload.clone())
            .collect();
        assert_eq!(
            sent,
            vec![stored],
            "only the first committed payload is ever sent"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn cancel_commits_the_ack_with_the_state() {
        let lanes = Lanes::new(Some("true")).await;
        lanes
            .link
            .hold_returns
            .store(2, std::sync::atomic::Ordering::SeqCst);
        lanes.launch("d1", 1).await;
        lanes.link.return_started.notified().await;
        let slot_id = lanes.row("d1").await.1;
        let lanes = lanes.reopen();
        boot_reconcile(&lanes.daemon).await.expect("reconcile");
        lanes.link.return_started.notified().await;
        assert!(
            lanes.lanes.live("d1").is_none(),
            "the replay runs without a driver"
        );

        let Cancelled::Acked(ack) = cancel(&lanes.daemon, &peer_ctx(ORIGIN), "d1", 2)
            .await
            .expect("cancel")
        else {
            panic!("a driverless returning row acks in the cancel tx");
        };
        assert_eq!(lanes.settled_row("d1").await.0, "cancelled");
        assert_eq!(
            lanes.ack("d1", 2).await,
            ack,
            "the ack committed with the state"
        );
        assert!(ack.exit_proven);
        lanes.lanes.settled("d1").await;
        lanes.assert_slot_freed(&slot_id).await;
        assert!(lanes.link.returns.lock().is_empty());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn cancel_interrupts_an_in_flight_upload_and_releases_the_slot() {
        let lanes = Lanes::new(Some("true")).await;
        lanes
            .link
            .hold_returns
            .store(1, std::sync::atomic::Ordering::SeqCst);
        lanes.launch("d1", 1).await;
        lanes.link.return_started.notified().await;
        let slot_id = lanes.row("d1").await.1;
        assert_eq!(
            cancel(&lanes.daemon, &peer_ctx(ORIGIN), "d1", 2)
                .await
                .expect("cancel"),
            Cancelled::Signalled
        );
        lanes.lanes.settled("d1").await;
        let (state, _, exited_at, _, upload) = lanes.settled_row("d1").await;
        assert_eq!((state.as_str(), upload), ("cancelled", true));
        let ack = lanes.ack("d1", 2).await;
        assert!(ack.exit_proven);
        assert_eq!(Some(acked_ms(&ack)), exited_at);
        lanes.assert_slot_freed(&slot_id).await;
        assert!(lanes.link.returns.lock().is_empty());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn boot_fails_a_returning_out_row_whose_bundle_digest_mismatches() {
        use std::io::Write;
        let lanes = Lanes::new(Some("true")).await;
        lanes
            .link
            .hold_returns
            .store(1, std::sync::atomic::Ordering::SeqCst);
        lanes
            .finalize_parked(true, FinalizeAt::Start)
            .await
            .release();
        lanes.link.return_started.notified().await;
        let slot_id = lanes.row("d1").await.1;
        std::fs::OpenOptions::new()
            .append(true)
            .open(lanes.slot_dir(&slot_id).join("out.bundle"))
            .expect("bundle")
            .write_all(b"tampered")
            .expect("tamper");

        let lanes = lanes.reopen();
        let report = boot_reconcile(&lanes.daemon).await.expect("reconcile");
        assert_eq!(report.settled, vec!["d1".to_owned()]);
        lanes.lanes.settled("d1").await;
        let (state, _, _, detail, _) = lanes.settled_row("d1").await;
        assert_eq!(state, "failed");
        assert!(detail.expect("detail").contains("bundle_sha256"));
        assert!(lanes.ack("d1", 1).await.exit_proven, "with a notice");
        assert_eq!(
            lanes.link.return_attempts.lock().len(),
            1,
            "the tampered bundle is never sent"
        );
        lanes.assert_slot_freed(&slot_id).await;
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn boot_reaps_finalization_cgroups_before_refinalizing() {
        let lanes = Lanes::new(Some("true")).await;
        let _parked = lanes.finalize_parked(false, FinalizeAt::Start).await;
        let slot_id = lanes.row("d1").await.1;
        let claim = slot_id.split_once(':').expect("slot id").1.to_owned();
        let (cgroup, mut child) = occupied_git_cgroup(&claim);

        let lanes = lanes.reopen();
        let refinalize = lanes.hold_finalize(FinalizeAt::Start);
        boot_reconcile(&lanes.daemon).await.expect("reconcile");
        refinalize.reached().await;
        assert!(!cgroup.exists(), "the claim's git cgroup is reaped first");
        assert!(
            !child.wait().expect("reap").success(),
            "its process was killed"
        );
        refinalize.release();
        lanes.lanes.settled("d1").await;
        assert_eq!(lanes.row("d1").await.0, "no_change");
        assert_eq!(lanes.link.returns.lock().len(), 1);
        lanes.assert_slot_freed(&slot_id).await;
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn boot_reaps_checkout_cgroups_before_releasing_a_claim_without_slot_id() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        let hold = lanes.hold_record(ProcState::Spawning, false);
        lanes.launch("d1", 1).await;
        hold.reached().await;
        let slot_id = lanes.row("d1").await.1;
        let claim = slot_id.split_once(':').expect("slot id").1.to_owned();
        let (cgroup, mut child) = occupied_git_cgroup(&claim);
        write(&lanes.daemon, |sql, _| {
            sql.execute(
                "UPDATE dispatch_worktrees SET slot_id = '' WHERE dispatch_id = 'd1'",
                [],
            )
            .map_err(internal)
        })
        .await
        .expect("crash before the slot_id write");

        let lanes = lanes.reopen();
        let report = boot_reconcile(&lanes.daemon).await.expect("reconcile");
        assert_eq!(report.settled, vec!["d1".to_owned()]);
        assert!(!cgroup.exists(), "the checkout's git cgroup is reaped");
        assert!(!child.wait().expect("reap").success());
        assert_eq!(lanes.row("d1").await.0, "failed");
        lanes.assert_slot_freed(&slot_id).await;
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn boot_refinalizes_a_returning_row_without_an_upload() {
        let lanes = Lanes::new(Some("true")).await;
        let _parked = lanes.finalize_parked(true, FinalizeAt::Start).await;
        let slot_id = lanes.row("d1").await.1;
        let (state, _, _, _, upload) = lanes.settled_row("d1").await;
        assert_eq!((state.as_str(), upload), ("returning", false));

        let lanes = lanes.reopen();
        boot_reconcile(&lanes.daemon).await.expect("reconcile");
        lanes.lanes.settled("d1").await;
        assert_eq!(lanes.row("d1").await.0, "returned");
        let returns = lanes.link.returns.lock().clone();
        let [(upload, bytes)] = returns.as_slice() else {
            panic!("one return: {returns:?}");
        };
        assert!(*bytes > 0, "the refinalized out bundle");
        assert!(matches!(
            upload.metadata,
            v1::bundle_chunk::Metadata::ReturnAttestation(_)
        ));
        lanes.assert_slot_freed(&slot_id).await;
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn finalization_after_lease_expiry_is_refused_and_expires_the_lane() {
        let lanes = Lanes::new(Some("true")).await;
        let hold = lanes.finalize_parked(false, FinalizeAt::BeforeCommit).await;
        let slot_id = lanes.row("d1").await.1;
        lanes.advance_past(lanes.lease("d1").await);
        hold.release();
        lanes.lanes.settled("d1").await;
        let (state, _, _, _, upload) = lanes.settled_row("d1").await;
        assert_eq!((state.as_str(), upload), ("expired", false));
        assert!(lanes.ack("d1", 1).await.exit_proven, "with a notice");
        assert!(lanes.link.return_attempts.lock().is_empty());
        lanes.assert_slot_freed(&slot_id).await;
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn boot_refinalize_after_lease_expiry_expires_the_lane() {
        let lanes = Lanes::new(Some("true")).await;
        let _parked = lanes.finalize_parked(false, FinalizeAt::Start).await;
        let (slot_id, lease) = (lanes.row("d1").await.1, lanes.lease("d1").await);
        let lanes = lanes.reopen();
        lanes.advance_past(lease);
        boot_reconcile(&lanes.daemon).await.expect("reconcile");
        lanes.lanes.settled("d1").await;
        let (state, _, _, _, upload) = lanes.settled_row("d1").await;
        assert_eq!((state.as_str(), upload), ("expired", false));
        assert!(lanes.ack("d1", 1).await.exit_proven, "with a notice");
        assert!(lanes.link.return_attempts.lock().is_empty());
        lanes.assert_slot_freed(&slot_id).await;
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn boot_replays_a_persisted_no_change_without_a_bundle_file() {
        let lanes = Lanes::new(Some("true")).await;
        lanes
            .link
            .hold_returns
            .store(1, std::sync::atomic::Ordering::SeqCst);
        lanes.launch("d1", 1).await;
        lanes.link.return_started.notified().await;
        let slot_id = lanes.row("d1").await.1;
        let lanes = lanes.reopen();
        assert!(!lanes.slot_dir(&slot_id).join("out.bundle").exists());
        boot_reconcile(&lanes.daemon).await.expect("reconcile");
        lanes.lanes.settled("d1").await;
        assert_eq!(lanes.row("d1").await.0, "no_change");
        let returns = lanes.link.returns.lock().clone();
        let [(upload, 0)] = returns.as_slice() else {
            panic!("one bundle-less replay: {returns:?}");
        };
        assert!(upload.bundle.is_none());
        assert!(matches!(
            upload.metadata,
            v1::bundle_chunk::Metadata::NoChangeReturn(_)
        ));
        lanes.assert_slot_freed(&slot_id).await;
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_dirty_tree_fails_the_return_with_a_capped_diagnostic() {
        let lanes = Lanes::new(Some(
            "i=0; while [ $i -lt 200 ]; do i=$((i+1)); : > dirty-file-$i.txt; done",
        ))
        .await;
        lanes.launch("d1", 1).await;
        lanes.lanes.settled("d1").await;
        let slot_id = lanes.row("d1").await.1;
        let (state, _, _, detail, upload) = lanes.settled_row("d1").await;
        assert_eq!((state.as_str(), upload), ("failed", false));
        let detail = detail.expect("detail");
        assert!(detail.len() <= MAX_FAILURE_DETAIL, "{}", detail.len());
        assert!(detail.contains("dirty-file-"), "{detail}");
        assert!(detail.contains("(+168 more)"), "{detail}");
        assert!(lanes.ack("d1", 1).await.exit_proven, "with a notice");
        assert!(
            lanes.link.return_attempts.lock().is_empty(),
            "never auto-committed or sent"
        );
        lanes.assert_slot_freed(&slot_id).await;
    }

    /// Waits on `progress` (taken before each read) until `d`'s row state satisfies `done`; bounded so a lost wake fails.
    async fn until_state(lanes: &Lanes, dispatch_id: &str, done: impl Fn(&str) -> bool) -> String {
        let wait = async {
            let mut progress = lanes.lanes.progress();
            loop {
                let state = lanes.row(dispatch_id).await.0;
                if done(&state) {
                    return state;
                }
                progress.changed().await.expect("progress");
            }
        };
        tokio::time::timeout(Duration::from_secs(60), wait)
            .await
            .unwrap_or_else(|_| panic!("{dispatch_id} never reached the expected state"))
    }

    async fn settled_within(lanes: &Lanes, dispatch_id: &str) {
        tokio::time::timeout(Duration::from_secs(60), lanes.lanes.settled(dispatch_id))
            .await
            .unwrap_or_else(|_| panic!("{dispatch_id} was never stopped and settled"));
    }

    #[test]
    fn a_published_lease_only_moves_forward() {
        let live = LiveLane::new(100);
        let mut lease = live.lease.subscribe();
        live.publish_lease(300);
        live.publish_lease(200);
        assert_eq!(
            *lease.borrow_and_update(),
            300,
            "an older renewal never replaces a newer one"
        );
        live.publish_lease(300);
        assert!(
            !lease.has_changed().expect("open"),
            "an equal lease is not a change"
        );
    }

    #[tokio::test]
    async fn a_failed_notice_enqueue_rolls_the_terminal_row_back_and_keeps_the_status() {
        let link = Arc::new(RecordingLink::default());
        let (_fx, daemon) = ready(&link).await;
        let lanes = daemon.mesh().peer_lanes().expect("lanes");
        write(&daemon, |sql, _| {
            sql.execute_batch(
                "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id, origin_env_id,
                   lease_expires_at, state, last_contact_ms, owner_epoch, dispatch_fence, lane_id, attempt_id, tip_sha)
                 VALUES ('d1', 'repo1', 'trusted', '', 'env-o', 9999999999999, 'launching', 0, 1, 1, 'lane-1', 'a1', '');
                 CREATE TRIGGER refuse_outbox BEFORE INSERT ON peer_outbox
                 BEGIN SELECT RAISE(ABORT, 'outbox refused by the test'); END;",
            )
            .map_err(internal)
        })
        .await
        .expect("seed");
        let refused = settle_terminal(
            &daemon,
            &lanes,
            "d1",
            Proof::NeverLaunched,
            None,
            None,
            None,
        )
        .await
        .expect_err("the notice could not be queued");
        assert_eq!(refused.code(), tonic::Code::Internal, "{refused:?}");
        assert!(refused.message().contains("outbox refused"), "{refused:?}");
        let (state, notices): (String, i64) = daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT state, (SELECT COUNT(*) FROM peer_outbox) FROM dispatch_worktrees WHERE dispatch_id = 'd1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .await
            .expect("row");
        assert_eq!(
            (state.as_str(), notices),
            ("launching", 0),
            "the terminal row and its notice commit together or not at all"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_lease_committed_before_the_timer_arms_seeds_the_watch() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        let spawned = lanes.hold_record(ProcState::Spawning, true);
        lanes.launch("d1", 1).await;
        spawned.reached().await;
        let renewed = lanes.lease("d1").await + 600_000;
        write(&lanes.daemon, move |sql, _| {
            sql.execute(
                "UPDATE dispatch_worktrees SET lease_expires_at = ?1 WHERE dispatch_id = 'd1'",
                params![renewed],
            )
            .map_err(internal)
        })
        .await
        .expect("a renewal that never reached the watch");
        let mut lease = lanes.live("d1").lease.subscribe();
        spawned.release();
        tokio::time::timeout(Duration::from_secs(60), lease.wait_for(|at| *at == renewed))
            .await
            .expect("the watch is seeded from the committed lease")
            .expect("watch");
        cancel(&lanes.daemon, &peer_ctx(ORIGIN), "d1", 2)
            .await
            .expect("cancel");
        settled_within(&lanes, "d1").await;
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_dropped_cancel_rpc_still_kills_the_lane() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        lanes.launch("d1", 1).await;
        until_state(&lanes, "d1", |state| state == "running").await;
        let hold = TestHold::new();
        *lanes.lanes.cancel_hold.lock() = Some(hold.clone());
        let rpc = {
            let daemon = lanes.daemon.clone();
            tokio::spawn(async move { cancel(&daemon, &peer_ctx(ORIGIN), "d1", 2).await })
        };
        hold.reached().await;
        assert_eq!(
            lanes.row("d1").await.0,
            "cancel_requested",
            "the cancel committed"
        );
        rpc.abort();
        assert!(rpc.await.expect_err("dropped").is_cancelled());
        hold.release();
        settled_within(&lanes, "d1").await;
        assert_eq!(lanes.row("d1").await.0, "cancelled");
        assert!(lanes.ack("d1", 2).await.exit_proven);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn the_hard_lease_stops_a_cancel_requested_lane_without_its_signal() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        lanes.launch("d1", 1).await;
        until_state(&lanes, "d1", |state| state == "running").await;
        write(&lanes.daemon, |sql, _| {
            sql.execute(
                "UPDATE dispatch_worktrees SET state = 'cancel_requested', dispatch_fence = 2 WHERE dispatch_id = 'd1'",
                [],
            )
            .map_err(internal)
        })
        .await
        .expect("a committed cancel whose kill signal was lost");
        lanes.advance_past(lanes.lease("d1").await);
        settled_within(&lanes, "d1").await;
        assert_eq!(lanes.row("d1").await.0, "cancelled");
        assert!(lanes.ack("d1", 2).await.exit_proven);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_failed_command_recovery_closes_admission_and_the_tick_settles_once_proven() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        lanes.launch("d1", 1).await;
        until_state(&lanes, "d1", |state| state == "running").await;
        let slot_id = lanes.row("d1").await.1;
        let ghost = seed_ghost_command(&lanes).await;

        let lanes = lanes.reopen();
        let _ = super::super::remote_command::boot_reconcile(&lanes.daemon).await;
        let report = boot_reconcile(&lanes.daemon).await.expect("reconcile");
        assert_eq!(report.unproven, vec!["d1".to_owned()]);
        assert!(report.settled.is_empty());
        let (state, proc_state, _, _, _) = lanes.settled_row("d1").await;
        assert_eq!(
            (state.as_str(), proc_state.as_deref()),
            ("stopping", Some("exited")),
            "the lane is proven exited; admission closed before readiness while its command is unproven"
        );
        assert!(lanes.owner_marker(&slot_id).exists(), "the slot is kept");
        assert_eq!(lanes.slot_released_at("d1").await, None);
        assert!(
            lanes.link.returns.lock().is_empty(),
            "no return is finalized"
        );

        let mut command = Request::new(v1::RunRemoteCommandRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: super::super::remote_command::command_request_id(
                    ORIGIN, "c-new",
                ),
                device_id: format!("peer:{ORIGIN}"),
                target: Some(v1::Target {
                    environment_id: lanes.daemon.environment_id().to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            command_id: "c-new".into(),
            dispatch_id: "d1".into(),
            lane_id: "lane-1".into(),
            dispatch_fence: 1,
            lease_id: "lease-d1".into(),
            lease_fence: 1,
            command_label: "build".into(),
            argv: vec!["/bin/true".into()],
        });
        command.extensions_mut().insert(peer_ctx(ORIGIN));
        let admitted =
            super::super::remote_command::run_remote_command(&lanes.daemon, command).await;
        assert!(
            admitted.as_ref().is_ok_and(|receipt| {
                receipt.issue.as_ref().and_then(|issue| issue.code)
                    == Some(v1::IssueCode::GateBlocked as i32)
            }),
            "no command is admitted into a lane without a supervisor: {admitted:?}"
        );
        let launched: i64 = scalar(
            &lanes.daemon,
            "SELECT COUNT(*) FROM remote_commands WHERE command_id = 'c-new'",
        )
        .await;
        assert_eq!(launched, 0);
        assert_eq!(
            code(renew(&lanes.daemon, &peer_ctx(ORIGIN), lanes.renewal("d1", 1)).await),
            Err(tonic::Code::FailedPrecondition),
            "nor is its lease renewed"
        );

        flush_outbox(&lanes.daemon).await;
        assert!(
            lanes.owner_marker(&slot_id).exists(),
            "nor freed by the tick while the command is unproven"
        );
        assert_eq!(lanes.row("d1").await.0, "stopping");
        std::fs::create_dir(&ghost).expect("the command's cgroup is reachable again");
        let wait = async {
            let mut progress = lanes.lanes.progress();
            flush_outbox(&lanes.daemon).await;
            while lanes.slot_released_at("d1").await.is_none() {
                progress.changed().await.expect("progress");
                flush_outbox(&lanes.daemon).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), wait)
            .await
            .expect("the tick settles the lane once its command's exit is proven");
        assert_eq!(lanes.row("d1").await.0, "expired");
        let notice = lanes.ack("d1", 1).await;
        assert!(notice.exit_proven);
        assert!(!lanes.owner_marker(&slot_id).exists(), "the slot is freed");
    }

    /// Gives `d1` a resource lease and an attached command whose cgroup is gone without a recorded exit; returns that path.
    async fn seed_ghost_command(lanes: &Lanes) -> PathBuf {
        lanes
            .daemon
            .host(|tx| {
                tx.put(v1::Lease {
                    r#ref: Some(tx.make_ref("leases", "lease-d1", 1)),
                    environment_id: tx.env.to_owned(),
                    resource_key: "build".into(),
                    slots: 1,
                    holder_id: "d1".into(),
                    fence: 1,
                    acquired_at: None,
                    revoking: false,
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("a resource lease the origin still holds");
        let ghost = CgroupRoot::ensure()
            .expect("delegated cgroup v2")
            .runs
            .join("run-cmd-ghost-b2");
        let (ghost_path, boot_id) = (
            ghost.to_string_lossy().into_owned(),
            lanes.daemon.mesh().clock().boot_id(),
        );
        write(&lanes.daemon, move |sql, _| {
            sql.execute(
                "INSERT INTO remote_commands (command_id, mission_id, lane_id, peer_env_id, owner_epoch,
                   dispatch_fence, lease_id, lease_fence, state, updated_cursor, dispatch_id, slot_claim,
                   sandbox_cgroup_path, sandbox_shim_pid, sandbox_start_identity, sandbox_boot_id, sandbox_proc_state)
                 VALUES ('c-ghost', '', 'lane-1', ?1, 1, 1, 'lease-d1', 1, 'running', 0, 'd1', '',
                   ?2, 1, 'gone', ?3, 'running')",
                params![ORIGIN, ghost_path, boot_id],
            )
            .map_err(internal)
        })
        .await
        .expect("an attached command whose cgroup vanished without a recorded exit");
        ghost
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_stopping_lane_whose_command_never_empties_does_not_hold_the_terminal_claim_sweep() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        lanes.launch("d1", 1).await;
        until_state(&lanes, "d1", |state| state == "running").await;
        let stuck_slot = lanes.row("d1").await.1;
        let ghost = seed_ghost_command(&lanes).await;
        let lanes = lanes.reopen();
        let _ = super::super::remote_command::boot_reconcile(&lanes.daemon).await;
        boot_reconcile(&lanes.daemon).await.expect("reconcile");
        assert_eq!(lanes.row("d1").await.0, "stopping");

        let (other_slot, _parked) = cancel_and_park_release(&lanes, "d2").await;
        lanes.lanes.abandon_supervisors();
        std::fs::create_dir(&ghost).expect("the command's cgroup is reachable again");
        let stuck = lanes
            .daemon
            .mesh()
            .failpoints()
            .barrier(Point::LaneProcessBeforeExitWait);

        flush_outbox(&lanes.daemon).await;
        stuck.reached().await;
        assert!(
            lanes.owner_marker(&other_slot).exists(),
            "the unrelated claim waits while the recovery is inside its bound"
        );
        lanes.clock.advance(RECOVERY_BOUND + Duration::from_secs(1));
        let wait = async {
            let mut progress = lanes.lanes.progress();
            while lanes.slot_released_at("d2").await.is_none() {
                progress.changed().await.expect("progress");
            }
        };
        tokio::time::timeout(Duration::from_secs(20), wait)
            .await
            .expect(
                "the bounded recovery gives up and the tick frees the unrelated terminal claim",
            );
        assert!(!lanes.owner_marker(&other_slot).exists());

        let (state, proc_state, exited_at, _, _) = lanes.settled_row("d1").await;
        assert_eq!(state, "stopping", "no proof, so the row stays quarantined");
        assert_eq!(proc_state.as_deref(), Some("exited"));
        assert!(exited_at.is_some(), "its lane exit was already proven");
        assert!(
            lanes.owner_marker(&stuck_slot).exists(),
            "and keeps its claim"
        );
        assert_eq!(lanes.slot_released_at("d1").await, None);
        let unproven: bool = lanes
            .daemon
            .query_ledger(|sql| Ok(super::super::remote_command::has_unproven(sql, "d1")?))
            .await
            .expect("marker");
        assert!(unproven, "the command's exit is still unproven");

        stuck.release();
        let wait = async {
            let mut progress = lanes.lanes.progress();
            flush_outbox(&lanes.daemon).await;
            while lanes.slot_released_at("d1").await.is_none() {
                progress.changed().await.expect("progress");
                flush_outbox(&lanes.daemon).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), wait)
            .await
            .expect("a later tick settles the lane once the command is proven");
        assert_eq!(lanes.row("d1").await.0, "expired");
        assert!(!lanes.owner_marker(&stuck_slot).exists());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_proven_command_from_an_earlier_cgroup_root_never_blocks_settlement() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        lanes.launch("d1", 1).await;
        until_state(&lanes, "d1", |state| state == "running").await;
        seed_ghost_command(&lanes).await;
        let lanes = lanes.reopen();
        let _ = super::super::remote_command::boot_reconcile(&lanes.daemon).await;
        boot_reconcile(&lanes.daemon).await.expect("reconcile");
        assert_eq!(lanes.row("d1").await.0, "stopping");
        write(&lanes.daemon, |sql, _| {
            sql.execute(
                "UPDATE remote_commands SET sandbox_exited_at_ms = 1, sandbox_proc_state = 'exited',
                   sandbox_cgroup_path = '/sys/fs/cgroup/gone.scope/akortd-runs/run-cmd-ghost-b2'
                 WHERE command_id = 'c-ghost'",
                [],
            )
            .map_err(internal)
        })
        .await
        .expect("a command proven under a delegation root that no longer exists");

        let wait = async {
            let mut progress = lanes.lanes.progress();
            flush_outbox(&lanes.daemon).await;
            while lanes.slot_released_at("d1").await.is_none() {
                progress.changed().await.expect("progress");
                flush_outbox(&lanes.daemon).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), wait)
            .await
            .expect("cleanup of a foreign proven path never holds the lane in stopping");
        assert_eq!(lanes.row("d1").await.0, "expired");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_timeout_between_the_exit_proof_and_the_cgroup_removal_still_removes_the_cgroup() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        lanes.launch("d1", 1).await;
        until_state(&lanes, "d1", |state| state == "running").await;
        let ghost = seed_ghost_command(&lanes).await;
        let lanes = lanes.reopen();
        let _ = super::super::remote_command::boot_reconcile(&lanes.daemon).await;
        boot_reconcile(&lanes.daemon).await.expect("reconcile");
        assert_eq!(lanes.row("d1").await.0, "stopping");

        std::fs::create_dir(&ghost).expect("the command's cgroup is reachable again");
        let proven = lanes
            .daemon
            .mesh()
            .failpoints()
            .barrier(Point::LaneProcessAfterExitCommit);
        flush_outbox(&lanes.daemon).await;
        proven.reached().await;
        lanes.clock.advance(RECOVERY_BOUND + Duration::from_secs(1));
        let mut progress = lanes.lanes.progress();
        while lanes.lanes.reclaim_running.load(Ordering::Acquire) {
            progress.changed().await.expect("progress");
        }
        assert_eq!(lanes.row("d1").await.0, "stopping");
        let unproven: bool = lanes
            .daemon
            .query_ledger(|sql| Ok(super::super::remote_command::has_unproven(sql, "d1")?))
            .await
            .expect("marker");
        assert!(!unproven, "the proof committed before the deadline fired");
        assert!(
            ghost.exists(),
            "the recovery was dropped before it removed the cgroup"
        );

        lanes
            .daemon
            .mesh()
            .failpoints()
            .clear(Point::LaneProcessAfterExitCommit);
        let wait = async {
            let mut progress = lanes.lanes.progress();
            flush_outbox(&lanes.daemon).await;
            while lanes.slot_released_at("d1").await.is_none() {
                progress.changed().await.expect("progress");
                flush_outbox(&lanes.daemon).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(60), wait)
            .await
            .expect("the next tick settles the lane");
        assert_eq!(lanes.row("d1").await.0, "expired");
        assert!(
            !ghost.exists(),
            "the next tick removes the proven command's cgroup"
        );
    }

    /// Settles `d` cancelled and parks its slot release, as a crash between the terminal commit and `release_slot`.
    async fn cancel_and_park_release(lanes: &Lanes, dispatch_id: &str) -> (String, Arc<TestHold>) {
        lanes.launch(dispatch_id, 1).await;
        until_state(lanes, dispatch_id, |state| state == "running").await;
        let hold = TestHold::new();
        *lanes.lanes.release_hold.lock() = Some((dispatch_id.to_owned(), hold.clone()));
        assert_eq!(
            cancel(&lanes.daemon, &peer_ctx(ORIGIN), dispatch_id, 2)
                .await
                .expect("cancel"),
            Cancelled::Signalled
        );
        hold.reached().await;
        assert_eq!(lanes.row(dispatch_id).await.0, "cancelled");
        (lanes.row(dispatch_id).await.1, hold)
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn repeated_crashes_between_the_terminal_commit_and_release_never_exhaust_the_pool() {
        let mut lanes = Lanes::new(Some("exec sleep 600")).await;
        let mut freed = Vec::new();
        for (dispatch_id, before_slot_id) in [("d1", false), ("d2", true)] {
            let (slot_id, _parked) = cancel_and_park_release(&lanes, dispatch_id).await;
            if before_slot_id {
                let id = dispatch_id.to_owned();
                write(&lanes.daemon, move |sql, _| {
                    sql.execute(
                        "UPDATE dispatch_worktrees SET slot_id = '' WHERE dispatch_id = ?1",
                        params![id],
                    )
                    .map_err(internal)
                })
                .await
                .expect("the claim exists before its slot_id write");
            }
            lanes = lanes.reopen();
            boot_reconcile(&lanes.daemon).await.expect("reconcile");
            assert!(
                !lanes.owner_marker(&slot_id).exists(),
                "{dispatch_id}: boot frees the terminal claim"
            );
            assert!(lanes.slot_released_at(dispatch_id).await.is_some());
            freed.push(slot_id);
        }
        lanes.launch("d3", 1).await;
        assert_eq!(
            until_state(&lanes, "d3", |state| !matches!(
                state,
                "starting" | "launching"
            ))
            .await,
            "running",
            "a slot is still free after repeated crashes"
        );
        cancel(&lanes.daemon, &peer_ctx(ORIGIN), "d3", 2)
            .await
            .expect("cancel");
        settled_within(&lanes, "d3").await;
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn the_sweep_tick_frees_a_terminal_claim_its_driver_dropped() {
        let lanes = Lanes::new(Some("exec sleep 600")).await;
        let (slot_id, _parked) = cancel_and_park_release(&lanes, "d1").await;
        lanes.lanes.abandon_supervisors();
        let wait = async {
            let mut progress = lanes.lanes.progress();
            flush_outbox(&lanes.daemon).await;
            while lanes.slot_released_at("d1").await.is_none() {
                progress.changed().await.expect("progress");
            }
        };
        tokio::time::timeout(Duration::from_secs(60), wait)
            .await
            .expect("the tick releases the terminal claim");
        assert!(!lanes.owner_marker(&slot_id).exists());
    }
}
