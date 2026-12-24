//! B5 · origin dispatch state machine: `DispatchBranch`, cancel, force-fence, `CancelAck`, lane return.
//!
//! Edit fence: while a row is `staging`, the S8 writer guard (`interlock::ownership_settled`) is the
//! fence against concurrent edits of the lane; [`S8EditFence`] adds nothing, and `record_snapshot`
//! re-proves the row is still `staging` at the fence before the capture is recorded.
//!
//! Startup: every `--mesh-lanes` boot goes through [`boot_mesh_lanes`], whose G4 [`mesh_cutover`]
//! refuses to enable lanes over pre-0011 mesh state before any reconciler runs.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use akort_mesh::canon;
use rusqlite::{OptionalExtension, params};
use tokio::sync::{Notify, Semaphore, broadcast};
use tokio_stream::{Stream, StreamExt};
use tonic::{Code, Status};

use super::bundle::{self, BundlePlan, EditFence, WipLimits, WipRequest};
use super::git::{ContainedGit, GitLimits, GitSandbox};
use super::lane_process::{CgroupRoot, LaneLauncher};
use super::promotion::{Promoter, PromotionRequest, StagingRef};
use super::quarantine::{
    AttemptBinding, AttemptKey, AttemptLedger, Quarantine, QuarantineLimits, QuarantineRequest,
    Quarantined,
};
use super::{
    ConnCtx, DispatchState, PEER_DEVICE_PREFIX, PromotionState, QuarantineDirection,
    QuarantineState, credentials, interlock,
};
use crate::Io;
use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, Rejection, issue};
use crate::storage::Tx;
use crate::v1;
use v1::IssueCode;

/// Legal origin-side transitions; the writer transaction enforces them.
pub fn can_transition(from: DispatchState, to: DispatchState) -> Result<bool, DaemonError> {
    use DispatchState::*;
    let fenced = matches!(to, PendingCredentialExpiry | DispatchOrphanedOnOfflinePeer);
    Ok(match from {
        Staging => matches!(to, Dispatched | Cancelled | Failed) || fenced,
        Dispatched => {
            matches!(
                to,
                Running | Completing | NoChange | CancelRequested | Cancelled | Failed
            ) || fenced
        }
        Running => {
            matches!(
                to,
                Completing | NoChange | CancelRequested | Cancelled | Failed
            ) || fenced
        }
        Completing => {
            matches!(
                to,
                Completed | NoChange | CancelRequested | Cancelled | Failed
            ) || fenced
        }
        CancelRequested => matches!(to, Cancelled | Failed) || fenced,
        PendingCredentialExpiry => matches!(to, DispatchOrphanedOnOfflinePeer | Cancelled),
        DispatchOrphanedOnOfflinePeer | Completed | NoChange | Cancelled | Failed => false,
    })
}

pub const DEFAULT_LEASE: Duration = Duration::from_secs(30 * 60);

/// Non-terminal origin rows `begin_dispatch` admits at once; past it DispatchBranch is GATE_BLOCKED.
pub const MAX_ACTIVE_DISPATCHES: usize = 64;
/// Bound on each unary origin→peer RPC.
pub const PEER_RPC_DEADLINE: Duration = Duration::from_secs(15);
/// Bound on streaming one dispatch bundle to the peer.
pub const UPLOAD_DEADLINE: Duration = Duration::from_secs(15 * 60);

/// Whether this environment's origin dispatcher is installed and has finished boot reconcile.
pub fn origin_ready(env_id: &str) -> bool {
    dispatcher(env_id).is_some_and(|dispatcher| dispatcher.is_ready())
}

/// Wakes every origin worker for `env_id` (each rescans durable rows); never awaits them.
pub fn sweep(env_id: &str) {
    if let Some(dispatcher) = dispatcher(env_id) {
        dispatcher.wake_all();
    }
}

static DISPATCHERS: LazyLock<parking_lot::Mutex<HashMap<String, Arc<Dispatcher>>>> =
    LazyLock::new(Default::default);

fn dispatcher(env_id: &str) -> Option<Arc<Dispatcher>> {
    DISPATCHERS.lock().get(env_id).cloned()
}

/// The S8 writer guard is the edit fence while a row is `staging` (see the module doc).
pub struct S8EditFence;

impl EditFence for S8EditFence {
    fn still_held(&self) -> Result<(), DaemonError> {
        Ok(())
    }
}

/// What [`install`] needs; `host: None` builds the production host once cgroup delegation is set up.
pub struct DispatcherConfig {
    pub edit_fence: Arc<dyn EditFence>,
    pub host: Option<DispatchHost>,
    pub lease: Duration,
    pub link: Arc<dyn OriginLink>,
}

impl DispatcherConfig {
    pub fn production() -> Self {
        Self {
            edit_fence: Arc::new(S8EditFence),
            host: None,
            lease: DEFAULT_LEASE,
            link: Arc::new(MeshOriginLink),
        }
    }
}

const MAX_DRIVES: usize = 8;
const MAX_RENEWS: usize = 64;
const WIP_GC_BATCH: usize = 64;
/// Resend cadence for Start, Cancel and failed renewals.
const RETRY: Duration = super::host_keys::SWEEP_INTERVAL;
/// Claimed Out returns not yet decided; reserved promotions first.
const SETTLE_SCAN: &str =
    "SELECT dispatch_id, dispatch_fence, peer_env_id, 0 FROM remote_dispatches
     WHERE return_attempt_id IS NOT NULL AND state IN ('completing','cancel_requested')
       AND promotion_state IN ('none','reserved')
     ORDER BY promotion_state = 'reserved' DESC, dispatch_id";

/// The last renewal of one dispatch (§2.6); `Stale` is an OK reply the writer did not persist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenewOutcome {
    Renewed { at: i64 },
    Refused(Code),
    Pending(Code),
    Stale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Job {
    Drive,
    Start,
    Cancel,
    Renew,
    Settle,
}

#[derive(Default)]
struct Wakes {
    drive: Notify,
    start: Notify,
    deadline: Notify,
    renew: Notify,
    settle: Notify,
    wip_gc: Notify,
}

impl Wakes {
    fn all(&self) {
        for notify in [
            &self.drive,
            &self.start,
            &self.deadline,
            &self.renew,
            &self.settle,
            &self.wip_gc,
        ] {
            notify.notify_one();
        }
    }
}

/// The daemon-owned origin dispatcher of one environment, held in a static per-env registry.
pub struct Dispatcher {
    pub config: DispatcherConfig,
    host: DispatchHost,
    ready: AtomicBool,
    wakes: Wakes,
    progress: tokio::sync::watch::Sender<u64>,
    busy: parking_lot::Mutex<HashSet<(Job, String)>>,
    retry_at: parking_lot::Mutex<HashMap<(Job, String), i64>>,
    /// The last renewal per dispatch, with the fence it was sent at.
    renewals: parking_lot::Mutex<HashMap<String, (u64, RenewOutcome)>>,
    drives: Arc<Semaphore>,
    renews: Arc<Semaphore>,
}

fn transient(status: &Status) -> bool {
    matches!(
        status.code(),
        Code::Unavailable
            | Code::DeadlineExceeded
            | Code::Cancelled
            | Code::Aborted
            | Code::ResourceExhausted
    )
}

fn ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

impl Dispatcher {
    pub fn host(&self) -> &DispatchHost {
        &self.host
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Bumped after every dispatcher commit; gates wait on it.
    pub fn progress(&self) -> tokio::sync::watch::Receiver<u64> {
        self.progress.subscribe()
    }

    pub fn renew_outcome(&self, dispatch_id: &str) -> Option<RenewOutcome> {
        self.renewals
            .lock()
            .get(dispatch_id)
            .map(|(_, outcome)| outcome.clone())
    }

    fn bump(&self) {
        self.progress.send_modify(|n| *n += 1);
    }

    fn wake_all(&self) {
        self.wakes.all();
    }

    /// After a dispatcher commit: gates see progress and every worker rescans.
    fn committed(&self) {
        self.bump();
        self.wake_all();
    }

    fn daemon(&self) -> &Arc<AkortDaemon> {
        &self.host.daemon
    }

    fn now(&self) -> i64 {
        self.daemon().mesh().clock().now_ms()
    }

    /// Claims `(job, id)` unless it is in flight (`Err(None)`) or backing off until `Err(Some(at))`.
    fn claim(&self, job: Job, id: &str, now: i64) -> Result<(), Option<i64>> {
        let key = (job, id.to_owned());
        if let Some(&at) = self.retry_at.lock().get(&key).filter(|&&at| at > now) {
            return Err(Some(at));
        }
        if !self.busy.lock().insert(key) {
            return Err(None);
        }
        Ok(())
    }

    fn release(&self, job: Job, id: &str, retry_at: Option<i64>) {
        let key = (job, id.to_owned());
        match retry_at {
            Some(at) => self.retry_at.lock().insert(key.clone(), at),
            None => self.retry_at.lock().remove(&key),
        };
        self.busy.lock().remove(&key);
        self.bump();
    }

    /// Boot step 9: the event loop on the post-commit broadcast plus every worker, then one full scan.
    pub fn start(self: &Arc<Self>) {
        self.spawn_workers();
        let events = self.daemon().store.events.subscribe();
        tokio::spawn(self.clone().run_events(events));
        self.wake_all();
    }

    /// Every commit wakes the workers; `Lagged` is a full scan, `Closed` one scan and then exit.
    pub async fn run_events<T: Clone>(self: Arc<Self>, mut events: broadcast::Receiver<T>) {
        let mut stop = self.daemon().shutdown_tx.subscribe();
        loop {
            tokio::select! {
                _ = stop.wait_for(|stopped| *stopped) => return,
                event = events.recv() => match event {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => self.wake_all(),
                    Err(broadcast::error::RecvError::Closed) => {
                        self.wake_all();
                        return;
                    }
                },
            }
        }
    }

    pub(crate) fn spawn_workers(self: &Arc<Self>) {
        self.spawn_worker(|wakes| &wakes.drive, |d| d.drive_pass());
        self.spawn_worker(|wakes| &wakes.start, |d| d.start_cancel_pass());
        self.spawn_worker(|wakes| &wakes.deadline, |d| d.deadline_pass());
        self.spawn_worker(|wakes| &wakes.renew, |d| d.renew_pass());
        self.spawn_worker(|wakes| &wakes.settle, |d| d.settle_pass());
        self.spawn_worker(|wakes| &wakes.wip_gc, |d| d.wip_gc_pass());
    }

    /// One worker: a pass per wake or at the pass's own BOOTTIME deadline; idle until ready.
    fn spawn_worker<F, Fut>(self: &Arc<Self>, wake: fn(&Wakes) -> &Notify, pass: F)
    where
        F: Fn(Arc<Self>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Option<i64>> + Send + 'static,
    {
        let this = self.clone();
        let mut stop = this.daemon().shutdown_tx.subscribe();
        tokio::spawn(async move {
            let clock = this.daemon().mesh().clock().clone();
            let mut next: Option<i64> = None;
            loop {
                let timer = async {
                    match next {
                        Some(at) => {
                            let wait = u64::try_from(at - clock.now_ms()).unwrap_or(0);
                            clock.boottime_deadline(Duration::from_millis(wait)).await
                        }
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = stop.wait_for(|stopped| *stopped) => return,
                    _ = wake(&this.wakes).notified() => {}
                    fired = timer => if let Err(error) = fired {
                        tracing::warn!(%error, "dispatcher deadline failed");
                        next = None;
                        continue;
                    },
                }
                next = if this.is_ready() {
                    pass(this.clone()).await
                } else {
                    None
                };
            }
        });
    }

    async fn try_ids<P: rusqlite::Params + Send + 'static>(
        &self,
        query: &'static str,
        params: P,
    ) -> Result<Vec<(String, u64, String, i64)>, Status> {
        self.daemon()
            .query_ledger(move |sql| {
                let mut stmt = sql.prepare(query)?;
                Ok(stmt
                    .query_map(params, |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)? as u64,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .await
    }

    async fn ids<P: rusqlite::Params + Send + 'static>(
        &self,
        query: &'static str,
        params: P,
    ) -> Vec<(String, u64, String, i64)> {
        self.try_ids(query, params).await.unwrap_or_else(|status| {
            tracing::warn!(%status, "dispatcher scan failed");
            Vec::new()
        })
    }

    async fn drive_pass(self: Arc<Self>) -> Option<i64> {
        let now = self.now();
        let rows = self
            .ids(
                "SELECT dispatch_id, dispatch_fence, peer_env_id, lease_expires_at FROM remote_dispatches
                 WHERE state = 'staging' AND cancel_requested = 0 ORDER BY dispatch_id LIMIT 64",
                [],
            )
            .await;
        let mut next = None;
        for (id, fence, _, _) in rows {
            let Ok(permit) = self.drives.clone().try_acquire_owned() else {
                break;
            };
            if let Err(at) = self.claim(Job::Drive, &id, now) {
                next = earliest(next, at);
                continue;
            }
            let this = self.clone();
            tokio::spawn(async move {
                let retry = this.drive(&id, fence).await;
                drop(permit);
                this.release(Job::Drive, &id, retry);
                this.wakes.drive.notify_one();
            });
        }
        next
    }

    /// A transport failure leaves the row `staging` for a later pass; anything else fails it (E1).
    async fn drive(&self, id: &str, fence: u64) -> Option<i64> {
        match self.try_drive(id).await {
            Ok(()) => None,
            Err(DriveError::Transport(status)) => {
                tracing::debug!(dispatch_id = id, %status, "dispatch drive retries");
                Some(self.now() + ms(RETRY))
            }
            Err(DriveError::Fatal(error)) => {
                tracing::warn!(dispatch_id = id, %error, "dispatch failed before Start");
                let failed = id.to_owned();
                if let Err(error) =
                    commit(self.daemon(), move |tx| mark_failed(tx, &failed, fence)).await
                {
                    tracing::warn!(dispatch_id = id, %error, "could not record the failure");
                    return Some(self.now() + ms(RETRY));
                }
                self.committed();
                None
            }
        }
    }

    async fn try_drive(&self, id: &str) -> Result<(), DriveError> {
        let daemon = self.daemon();
        let row = load_row(daemon, id).await?;
        if row.state != DispatchState::Staging || row.cancel_requested {
            return Ok(());
        }
        let capture = if row.dispatched_sha.is_empty() {
            self.capture(&row).await?
        } else {
            self.retained(&row)?
        };
        let mut out = self.bundle(&row, &capture, None).await?;
        let mut receipt = self.stream(&row, &out).await?;
        let missing = receipt
            .missing
            .as_ref()
            .is_some_and(|missing| !missing.shas.is_empty());
        // Whatever the negotiated plan assumed the peer held (a base or the empty-delta tip) may have vanished.
        if !receipt.accepted && missing && out.plan != BundlePlan::Full {
            out = self.bundle(&row, &capture, Some(BundlePlan::Full)).await?;
            receipt = self.stream(&row, &out).await?;
        }
        let staging_ref = receipt
            .staging_ref
            .clone()
            .filter(|_| receipt.accepted)
            .ok_or_else(|| {
                DaemonError::QuarantineRejected("peer did not stage the dispatch bundle".into())
            })?;
        let attempt_id = staging_ref
            .strip_prefix(&format!("refs/akort/staging/{id}/"))
            .filter(|attempt| valid_id(attempt))
            .ok_or_else(|| {
                DaemonError::QuarantineRejected("peer named a foreign staging ref".into())
            })?
            .to_owned();
        let (id, fence, clock) = (id.to_owned(), row.fence, daemon.mesh().clock().clone());
        commit(daemon, move |tx| {
            commit_start(tx, &id, fence, &attempt_id, &staging_ref, clock.now_ms()).map(drop)
        })
        .await?;
        self.committed();
        Ok(())
    }

    /// Op W under the edit fence, then the snapshot, written once (`dispatched_sha = ''`).
    async fn capture(&self, row: &DispatchRow) -> Result<bundle::WipCapture, DaemonError> {
        let lanes = &self.host;
        let worktree = resolve_worktree(row)?;
        let capture = bundle::capture_wip(
            &lanes.sandbox,
            self.config.edit_fence.as_ref(),
            &WipRequest {
                dispatch_id: row.dispatch_id.clone(),
                worktree,
                wip_dir: lanes.layout.wip_dir(&row.dispatch_id)?,
                ro_dir: lanes.layout.ro_dir(),
                include_untracked: row.include_untracked,
            },
            &WipLimits::default(),
        )
        .await?;
        let (id, fence, head, tip) = (
            row.dispatch_id.clone(),
            row.fence,
            capture.head_sha.clone(),
            capture.tip_sha.clone(),
        );
        commit(&lanes.daemon, move |tx| {
            record_snapshot(tx, &id, fence, &head, &tip)
        })
        .await?;
        self.committed();
        Ok(capture)
    }

    /// The snapshot a previous drive recorded: `wip.git` keeps its dispatch ref.
    fn retained(&self, row: &DispatchRow) -> Result<bundle::WipCapture, DaemonError> {
        let worktree = resolve_worktree(row)?;
        Ok(bundle::WipCapture {
            head_sha: row.base_sha.clone(),
            tip_sha: row.dispatched_sha.clone(),
            ref_name: format!("refs/akort/dispatch/{}/in", row.dispatch_id),
            wip_git: self.host.layout.wip_dir(&row.dispatch_id)?.join("wip.git"),
            common_objects: repo_common_dir(&worktree)?.join("objects"),
        })
    }

    /// Negotiation (unless `plan` is forced), then the signed manifest or `EmptyDeltaNotice`.
    async fn bundle(
        &self,
        row: &DispatchRow,
        capture: &bundle::WipCapture,
        plan: Option<BundlePlan>,
    ) -> Result<WipBundleOut, DriveError> {
        let lanes = &self.host;
        let daemon = &lanes.daemon;
        let repo_id = row.repo_id.clone().unwrap_or_default();
        let plan = match plan {
            Some(plan) => plan,
            None => {
                let mut candidates = vec![capture.tip_sha.clone()];
                if capture.head_sha != capture.tip_sha {
                    candidates.push(capture.head_sha.clone());
                }
                let request = v1::NegotiateBundleRefsRequest {
                    repo_id: repo_id.clone(),
                    candidate_tips: candidates,
                    owner_epoch: row.owner_epoch,
                    dispatch_fence: row.fence,
                };
                let negotiated = self
                    .config
                    .link
                    .negotiate(daemon, &row.peer_env_id, request)
                    .await
                    .map_err(|status| DriveError::peer(&row.peer_env_id, status))?;
                BundlePlan::from_response(&capture.tip_sha, &negotiated)?
            }
        };
        let keys = daemon
            .mesh()
            .host_keys()
            .ok_or_else(|| DaemonError::Invalid("host keys are not installed".into()))?;
        if plan == BundlePlan::Empty {
            let fields = canon::EmptyDeltaFields {
                repo_id: &repo_id,
                base_sha: &capture.tip_sha,
                tip_sha: &capture.tip_sha,
                ref_name: &capture.ref_name,
                dispatch_id: &row.dispatch_id,
                owner_epoch: row.owner_epoch,
                dispatch_fence: row.fence,
            };
            let sig = canon::sign(&keys.ed25519, &canon::empty_delta_notice(&fields)).to_vec();
            return Ok(WipBundleOut {
                bundle: None,
                metadata: v1::bundle_chunk::Metadata::EmptyDelta(v1::EmptyDeltaNotice {
                    repo_id,
                    base_sha: capture.tip_sha.clone(),
                    tip_sha: capture.tip_sha.clone(),
                    ref_name: capture.ref_name.clone(),
                    dispatch_id: row.dispatch_id.clone(),
                    owner_epoch: row.owner_epoch,
                    dispatch_fence: row.fence,
                    sender_ed25519_sig: sig,
                }),
                dispatch_id: row.dispatch_id.clone(),
                plan,
            });
        }
        let wip_dir = lanes.layout.wip_dir(&row.dispatch_id)?;
        let common = capture
            .common_objects
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| DaemonError::Invalid("repo common dir has no parent".into()))?;
        let wip = ContainedGit::private(
            &lanes.sandbox,
            &capture.wip_git,
            &wip_dir,
            &lanes.layout.ro_dir(),
        )
        .with_alternates([capture.common_objects.clone()])
        .with_ro(&common);
        let path =
            bundle::create_bundle(&wip, &capture.ref_name, &plan, &wip_dir.join("in.bundle"))
                .await?
                .ok_or_else(|| DaemonError::Invalid("bundle plan produced no bundle".into()))?;
        let mut manifest = v1::BundleManifest {
            dispatch_id: row.dispatch_id.clone(),
            repo_id,
            expected_prerequisites: plan.prerequisites(),
            advertised_ref: capture.ref_name.clone(),
            expected_tip_sha: capture.tip_sha.clone(),
            bundle_sha256: hex::encode(bundle::file_sha256(&path)?),
            owner_epoch: row.owner_epoch,
            dispatch_fence: row.fence,
            sender_ed25519_sig: Vec::new(),
        };
        bundle::sign_manifest(&keys.ed25519, &mut manifest);
        Ok(WipBundleOut {
            bundle: Some(path),
            metadata: v1::bundle_chunk::Metadata::Manifest(manifest),
            dispatch_id: row.dispatch_id.clone(),
            plan,
        })
    }

    async fn stream(
        &self,
        row: &DispatchRow,
        out: &WipBundleOut,
    ) -> Result<v1::BundleReceipt, DriveError> {
        self.config
            .link
            .stream_bundle(self.daemon(), &row.peer_env_id, chunk_stream(out)?)
            .await
            .map_err(|status| DriveError::peer(&row.peer_env_id, status))
    }

    /// Replays each unacked persisted Start byte for byte, and resends Cancel until E3 lands.
    async fn start_cancel_pass(self: Arc<Self>) -> Option<i64> {
        let now = self.now();
        let mut next = None;
        let starts = self
            .ids(
                "SELECT dispatch_id, dispatch_fence, peer_env_id, lease_expires_at FROM remote_dispatches
                 WHERE state = 'dispatched' AND start_acked_at_ms IS NULL
                   AND length(start_request) > 0 AND lease_expires_at > ?1",
                [now],
            )
            .await;
        for (id, fence, peer, _) in starts {
            if let Err(at) = self.claim(Job::Start, &id, now) {
                next = earliest(next, at);
                continue;
            }
            let this = self.clone();
            tokio::spawn(async move {
                let retry = this.send_start(&id, fence, &peer).await;
                this.release(Job::Start, &id, retry);
            });
        }
        let cancels = self
            .ids(
                "SELECT dispatch_id, dispatch_fence, peer_env_id, 0 FROM remote_dispatches
                 WHERE state = 'cancel_requested' AND peer_exit_proven_at_ms IS NULL",
                [],
            )
            .await;
        for (id, fence, peer, _) in cancels {
            if let Err(at) = self.claim(Job::Cancel, &id, now) {
                next = earliest(next, at);
                continue;
            }
            let this = self.clone();
            tokio::spawn(async move {
                this.send_cancel(&id, fence, &peer).await;
                this.release(Job::Cancel, &id, Some(this.now() + ms(RETRY)));
            });
        }
        next
    }

    async fn send_start(&self, id: &str, fence: u64, peer: &str) -> Option<i64> {
        let daemon = self.daemon();
        let key = id.to_owned();
        let bytes = daemon
            .query_ledger(move |sql| {
                Ok(sql
                    .query_row(
                        "SELECT start_request FROM remote_dispatches WHERE dispatch_id = ?1",
                        params![key],
                        |r| r.get::<_, Option<Vec<u8>>>(0),
                    )
                    .optional()?
                    .flatten())
            })
            .await
            .ok()
            .flatten()?;
        let request = match <v1::StartRemoteLaneRequest as prost::Message>::decode(bytes.as_slice())
        {
            Ok(request) => request,
            Err(error) => {
                tracing::warn!(dispatch_id = id, %error, "persisted Start does not decode");
                return None;
            }
        };
        let clock = daemon.mesh().clock().clone();
        let key = id.to_owned();
        let decided = match self.config.link.start(daemon, peer, request).await {
            Ok(_) => write(daemon, move |tx| ack_start(tx, &key, fence, clock.now_ms())).await,
            Err(status) if transient(&status) => return Some(self.now() + ms(RETRY)),
            Err(status) => {
                tracing::info!(dispatch_id = id, %status, "peer refused Start");
                write(daemon, move |tx| {
                    abort_start(tx, &key, fence, CancelOrigin::StartRefused, clock.now_ms())
                })
                .await
            }
        };
        match decided {
            Ok(_) => {
                self.committed();
                None
            }
            Err(error) => {
                tracing::warn!(dispatch_id = id, %error, "Start outcome not recorded");
                Some(self.now() + ms(RETRY))
            }
        }
    }

    async fn send_cancel(&self, id: &str, fence: u64, peer: &str) {
        let daemon = self.daemon();
        let request = v1::CancelDispatchRequest {
            meta: Some(peer_meta(daemon.environment_id(), peer)),
            dispatch_id: id.to_owned(),
            dispatch_fence: fence,
            reason: None,
        };
        let (key, now) = (id.to_owned(), self.now());
        match self.config.link.cancel(daemon, peer, request).await {
            Ok((receipt, noise))
                if tombstone_proof(&receipt, id, fence, daemon.environment_id()) =>
            {
                if crate::failpoint_async!(
                    daemon.mesh(),
                    super::failpoint::Point::CancelAfterTombstoneDecode
                )
                .is_err()
                {
                    return;
                }
                let peer = peer.to_owned();
                let clock = daemon.mesh().clock().clone();
                match commit(daemon, move |tx| {
                    apply_tombstone_receipt(tx, &key, &peer, &noise, fence, clock.now_ms())
                })
                .await
                {
                    Ok(()) => self.committed(),
                    Err(error) => {
                        tracing::warn!(dispatch_id = id, %error, "tombstone proof not recorded")
                    }
                }
            }
            Ok(_) => {}
            Err(status) if classify(&status) == PeerVerdict::Offline => {
                if commit(daemon, move |tx| mark_stale_peer(tx, &key, now))
                    .await
                    .is_ok()
                {
                    self.bump();
                }
            }
            Err(_) => {}
        }
    }

    /// §2.1 item 3: aborts every unacked Start whose lease passed, whether or not its RPC is in flight.
    async fn deadline_pass(self: Arc<Self>) -> Option<i64> {
        let now = self.now();
        let rows = self
            .ids(
                "SELECT dispatch_id, dispatch_fence, peer_env_id, lease_expires_at FROM remote_dispatches
                 WHERE state = 'dispatched' AND start_acked_at_ms IS NULL",
                [],
            )
            .await;
        let mut next = None;
        for (id, fence, _, lease) in rows {
            if lease > now {
                next = earliest(next, Some(lease));
                continue;
            }
            let clock = self.daemon().mesh().clock().clone();
            let aborted = write(self.daemon(), move |tx| {
                abort_start(tx, &id, fence, CancelOrigin::StartExpired, clock.now_ms())
            })
            .await;
            match aborted {
                Ok(Ok(true)) => self.committed(),
                Ok(Ok(false)) => {}
                Ok(Err(_)) | Err(_) => next = earliest(next, Some(now + ms(RETRY))),
            }
        }
        next
    }

    /// §2.6: renews each live lease at `lease − margin`; expired origin leases are left to E3.
    async fn renew_pass(self: Arc<Self>) -> Option<i64> {
        let now = self.now();
        let lease = ms(self.config.lease);
        let margin = (lease / 3).max(3 * ms(super::host_keys::SWEEP_INTERVAL));
        let rows = self
            .ids(
                "SELECT dispatch_id, dispatch_fence, peer_env_id, lease_expires_at FROM remote_dispatches
                 WHERE state IN ('dispatched','running') AND lease_expires_at > ?1",
                [now],
            )
            .await;
        let mut next = None;
        for (id, fence, peer, expires) in rows {
            let due = expires - margin;
            if due > now {
                next = earliest(next, Some(due));
                continue;
            }
            // A definitive refusal (e.g. the peer's return is committed) is never resent at that fence.
            if matches!(self.renewals.lock().get(&id), Some((at, RenewOutcome::Refused(_))) if *at == fence)
            {
                continue;
            }
            if let Err(at) = self.claim(Job::Renew, &id, now) {
                next = earliest(next, at);
                continue;
            }
            let Ok(permit) = self.renews.clone().try_acquire_owned() else {
                self.release(Job::Renew, &id, Some(now + ms(RETRY)));
                next = earliest(next, Some(now + ms(RETRY)));
                continue;
            };
            let this = self.clone();
            tokio::spawn(async move {
                let retry = this.renew(&id, fence, &peer, now + lease).await;
                drop(permit);
                this.release(Job::Renew, &id, retry);
                this.wakes.renew.notify_one();
            });
        }
        next
    }

    async fn renew(&self, id: &str, fence: u64, peer: &str, requested: i64) -> Option<i64> {
        let daemon = self.daemon();
        let request = v1::RenewDispatchLeaseRequest {
            meta: Some(peer_meta(daemon.environment_id(), peer)),
            dispatch_id: id.to_owned(),
            dispatch_fence: fence,
            lease_expires_at: timestamp(requested),
        };
        let (outcome, retry) = match self.config.link.renew(daemon, peer, request).await {
            Ok(_) => {
                let (key, clock) = (id.to_owned(), daemon.mesh().clock().clone());
                let persisted = write(daemon, move |tx| {
                    let wnow = clock.now_ms();
                    persist_renewal(tx, &key, fence, requested, wnow).map(|n| (n, wnow))
                })
                .await;
                match persisted {
                    Ok(Ok((true, at))) => (RenewOutcome::Renewed { at }, None),
                    Ok(Ok((false, _))) => (RenewOutcome::Stale, None),
                    Ok(Err(_)) | Err(_) => (
                        RenewOutcome::Pending(Code::Internal),
                        Some(self.now() + ms(RETRY)),
                    ),
                }
            }
            Err(status) if transient(&status) => (
                RenewOutcome::Pending(status.code()),
                Some(self.now() + ms(RETRY)),
            ),
            Err(status) => (RenewOutcome::Refused(status.code()), None),
        };
        self.renewals.lock().insert(id.to_owned(), (fence, outcome));
        retry
    }

    /// Every claimed return not yet decided: resume publish/closure/promote, or settle its reservation.
    async fn settle_pass(self: Arc<Self>) -> Option<i64> {
        let now = self.now();
        let mut next = None;
        for (id, _, _, _) in self.ids(SETTLE_SCAN, []).await {
            if let Err(at) = self.claim(Job::Settle, &id, now) {
                next = earliest(next, at);
                continue;
            }
            let this = self.clone();
            tokio::spawn(async move {
                let retry = this.settle_claimed(&id).await;
                this.release(Job::Settle, &id, retry);
                this.wakes.settle.notify_one();
            });
        }
        next
    }

    /// The RPC's settle, in a daemon-owned task so a dropped RPC never strands the claim; skipped while held.
    async fn settle_now(self: &Arc<Self>, id: &str) {
        if self.claim(Job::Settle, id, self.now()).is_err() {
            return;
        }
        let (this, id) = (self.clone(), id.to_owned());
        let settled = tokio::spawn(async move {
            let retry = this.settle_claimed(&id).await;
            this.release(Job::Settle, &id, retry);
            this.wakes.settle.notify_one();
        });
        let _ = settled.await;
    }

    async fn settle_claimed(&self, id: &str) -> Option<i64> {
        match self.settle(id).await {
            Ok(()) => {
                self.committed();
                None
            }
            Err(error) => {
                tracing::info!(dispatch_id = id, %error, "return settlement stays pending");
                Some(self.now() + ms(RETRY))
            }
        }
    }

    /// One claimed return toward its decision (§2.4); `Err` is pending and leaves every durable record.
    async fn settle(&self, id: &str) -> Result<(), DaemonError> {
        let row = load_row(self.daemon(), id).await?;
        let (Some(attempt_id), Some(repo)) = (&row.return_attempt_id, &row.repo_common_dir) else {
            return Ok(());
        };
        let repo = PathBuf::from(repo);
        let promoter = self.host.promoter();
        match (row.state, row.promotion_state) {
            (_, PromotionState::Reserved) => promoter.settle_reserved(id, &repo).await.map(drop),
            (DispatchState::Completing, PromotionState::None) => {
                self.publish_and_promote(&row, &repo, attempt_id).await
            }
            (DispatchState::CancelRequested, PromotionState::None) => promoter
                .promote(&self.promotion(&row, &repo, attempt_id)?)
                .await
                .map(drop),
            _ => Ok(()),
        }
    }

    fn promotion(
        &self,
        row: &DispatchRow,
        repo: &Path,
        attempt_id: &str,
    ) -> Result<PromotionRequest, DaemonError> {
        let key = AttemptKey {
            dispatch_id: row.dispatch_id.clone(),
            attempt_id: attempt_id.to_owned(),
            direction: QuarantineDirection::OriginReturn,
        };
        Ok(PromotionRequest {
            dispatch_id: row.dispatch_id.clone(),
            repo: repo.to_path_buf(),
            target_ref: format!("refs/akort/lanes/{}", row.lane_id),
            candidate: row
                .result_head_sha
                .clone()
                .ok_or_else(|| DaemonError::Invalid("a claimed return without its head".into()))?,
            fence: row.fence,
            attempt_id: attempt_id.to_owned(),
            staging: Some(StagingRef {
                git_dir: self.host.layout.import_repo(repo)?,
                ref_name: key.staging_ref(),
            }),
        })
    }

    /// Lane Q's call contract: publish the claimed attempt's packs, prove the destination closure, then mark it
    /// published and promote (`Verified`) or commit `fail_publish` (`Missing`); a probe error stays pending.
    async fn publish_and_promote(
        &self,
        row: &DispatchRow,
        repo: &Path,
        attempt_id: &str,
    ) -> Result<(), DaemonError> {
        let layout = &self.host.layout;
        let user_objects = repo.join("objects");
        let imp = layout.import_repo(repo)?;
        let staged = staged_return(self.daemon(), &row.dispatch_id, attempt_id).await?;
        let quarantine = self.host.quarantine();
        quarantine
            .publish_packs(&staged, &imp, &user_objects)
            .await?;
        let request = self.promotion(row, repo, attempt_id)?;
        let probe = layout.closure_dir(&row.dispatch_id)?;
        std::fs::create_dir_all(&probe)?;
        let verdict = quarantine
            .verify_destination_closure(&probe, &layout.ro_dir(), &user_objects, &request.candidate)
            .await?;
        match verdict.failure_reason() {
            None => {
                quarantine.record_published(&staged).await?;
                self.host.promoter().promote(&request).await?;
            }
            Some(reason) => {
                let (id, fence, return_id) = (
                    row.dispatch_id.clone(),
                    row.fence,
                    row.return_id.clone().unwrap_or_default(),
                );
                commit(self.daemon(), move |tx| {
                    fail_publish(tx, &id, fence, &return_id, &reason)
                })
                .await?;
            }
        }
        super::quarantine::remove_attempt(&probe)
    }

    /// Origin boot (§2.5) before readiness: reserved promotions, claimed returns, parked rows, expired Starts.
    async fn reconcile(self: &Arc<Self>) -> Result<(), DaemonError> {
        let scan = |status: Status| DaemonError::Invalid(status.message().to_owned());
        let reserved = self
            .try_ids(
                "SELECT dispatch_id, dispatch_fence, peer_env_id, 0 FROM remote_dispatches
                 WHERE promotion_state = 'reserved'",
                [],
            )
            .await
            .map_err(scan)?;
        let claimed = self.try_ids(SETTLE_SCAN, []).await.map_err(scan)?;
        for (id, _, _, _) in reserved.iter().chain(&claimed) {
            if let Err(error) = self.settle(id).await {
                tracing::warn!(dispatch_id = id, %error, "boot settlement stays pending");
            }
        }
        let parked = self
            .try_ids(
                "SELECT dispatch_id, dispatch_fence, peer_env_id, 0 FROM remote_dispatches
                 WHERE state = 'pending_credential_expiry'",
                [],
            )
            .await
            .map_err(scan)?;
        for (id, fence, _, _) in parked {
            let clock = self.daemon().mesh().clock().clone();
            commit(self.daemon(), move |tx| {
                let current = row(tx, &id)?;
                if current.state != DispatchState::PendingCredentialExpiry || current.fence != fence
                {
                    return Ok(());
                }
                settle_fenced(tx, &current, false, clock.now_ms()).map(drop)
            })
            .await?;
        }
        self.clone().deadline_pass().await;
        Ok(())
    }

    /// Terminal rows on `remote_dispatches_wip_gc_idx`: `rm -r wip/<d>`, then `wip_removed_at_ms`.
    async fn wip_gc_pass(self: Arc<Self>) -> Option<i64> {
        let rows = self
            .ids(
                "SELECT dispatch_id, 0, '', 0 FROM remote_dispatches
                 WHERE wip_removed_at_ms IS NULL
                   AND state IN ('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer')
                 LIMIT 64",
                [],
            )
            .await;
        let mut removed = 0;
        for (id, _, _, _) in rows {
            let Ok(dir) = self.host.layout.wip_dir(&id) else {
                continue;
            };
            let gone = tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&dir) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            })
            .await;
            if !matches!(gone, Ok(Ok(()))) {
                tracing::warn!(dispatch_id = id, "WIP removal failed; retried next pass");
                continue;
            }
            let clock = self.daemon().mesh().clock().clone();
            let marked = commit(self.daemon(), move |tx| {
                tx.sql()
                    .execute(
                        "UPDATE remote_dispatches SET wip_removed_at_ms = ?2
                         WHERE dispatch_id = ?1 AND wip_removed_at_ms IS NULL",
                        params![id, clock.now_ms()],
                    )
                    .map_err(sql_err)
            })
            .await;
            if marked.is_ok() {
                removed += 1;
            }
        }
        if removed > 0 {
            self.bump();
        }
        if removed == WIP_GC_BATCH {
            self.wakes.wip_gc.notify_one();
        }
        None
    }
}

fn earliest(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

enum DriveError {
    Transport(Status),
    Fatal(DaemonError),
}

impl DriveError {
    fn peer(env_id: &str, status: Status) -> Self {
        if transient(&status) {
            Self::Transport(status)
        } else {
            Self::Fatal(peer_error(env_id, &status))
        }
    }
}

impl From<DaemonError> for DriveError {
    fn from(error: DaemonError) -> Self {
        Self::Fatal(error)
    }
}

/// Boot step 4: registers this environment's dispatcher, not ready; replaces one from an earlier open.
pub fn install(
    daemon: &Arc<AkortDaemon>,
    mut config: DispatcherConfig,
) -> Result<Arc<Dispatcher>, DaemonError> {
    let mut host = match config.host.take() {
        Some(host) => host,
        None => DispatchHost::for_daemon(daemon)?,
    };
    host.lease = config.lease;
    let dispatcher = Arc::new(Dispatcher {
        config,
        host,
        ready: AtomicBool::new(false),
        wakes: Wakes::default(),
        progress: tokio::sync::watch::channel(0).0,
        busy: Default::default(),
        retry_at: Default::default(),
        renewals: Default::default(),
        drives: Arc::new(Semaphore::new(MAX_DRIVES)),
        renews: Arc::new(Semaphore::new(MAX_RENEWS)),
    });
    DISPATCHERS
        .lock()
        .insert(daemon.environment_id().to_owned(), dispatcher.clone());
    Ok(dispatcher)
}

/// Boot step 8: origin reconcile of the current roots (§2.5 steps 1–4), then readiness.
pub async fn boot_reconcile(daemon: &Arc<AkortDaemon>) -> Result<(), DaemonError> {
    let dispatcher = dispatcher(daemon.environment_id())
        .ok_or_else(|| DaemonError::Invalid("origin dispatcher is not installed".into()))?;
    dispatcher.reconcile().await?;
    dispatcher.ready.store(true, Ordering::Release);
    dispatcher.bump();
    Ok(())
}

/// The inputs of [`boot_mesh_lanes`]; `peer_lanes: None` is `PeerLanes::default_for`.
pub struct MeshLanesConfig {
    pub peer_lanes: Option<Arc<super::peer_lane::PeerLanes>>,
    pub dispatcher: DispatcherConfig,
}

impl MeshLanesConfig {
    pub fn production() -> Self {
        Self {
            peer_lanes: None,
            dispatcher: DispatcherConfig::production(),
        }
    }
}

/// What a successful [`boot_mesh_lanes`] leaves running.
pub struct MeshLanes {
    pub dispatcher: Arc<Dispatcher>,
}

#[derive(Debug)]
pub enum MeshBootError {
    /// G4 refused: nothing was reconciled and the cutover is not stamped.
    Cutover(CutoverRefusal),
    Step {
        step: &'static str,
        error: DaemonError,
    },
}

impl std::fmt::Display for MeshBootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cutover(refusal) => refusal.fmt(f),
            Self::Step { step, error } => write!(f, "mesh lanes: {step} failed: {error}"),
        }
    }
}

impl std::error::Error for MeshBootError {}

fn step<T>(step: &'static str, result: Result<T, DaemonError>) -> Result<T, MeshBootError> {
    result.map_err(|error| MeshBootError::Step { step, error })
}

/// The only `--mesh-lanes` startup path (akortd and in-process gates), in the fixed G4 order.
pub async fn boot_mesh_lanes(
    daemon: &Arc<AkortDaemon>,
    config: MeshLanesConfig,
) -> Result<MeshLanes, MeshBootError> {
    step("cgroup delegation", CgroupRoot::ensure().map(drop))?;
    step("record runs root", record_runs_root(daemon).await)?;
    let peer_lanes = config
        .peer_lanes
        .unwrap_or_else(|| super::peer_lane::PeerLanes::default_for(daemon));
    step(
        "peer lane install",
        super::peer_lane::install(daemon, peer_lanes),
    )?;
    let dispatcher = step("dispatcher install", install(daemon, config.dispatcher))?;
    mesh_cutover(daemon).await?;
    step(
        "remote command reconcile",
        super::remote_command::boot_reconcile(daemon)
            .await
            .map_err(|status| DaemonError::Invalid(status.message().to_owned())),
    )?;
    step(
        "peer lane reconcile",
        super::peer_lane::boot_reconcile(daemon).await.map(drop),
    )?;
    step("origin reconcile", boot_reconcile(daemon).await)?;
    // Keyed on ledger membership alone, so a reconcile that failed or was skipped never loses its cgroup.
    step("orphan git runs", reap_orphan_git_runs(daemon).await)?;
    dispatcher.start();
    Ok(MeshLanes { dispatcher })
}

/// Reaps every git run cgroup that no ledger row names, in any state.
async fn reap_orphan_git_runs(daemon: &Arc<AkortDaemon>) -> Result<(), DaemonError> {
    let ledgered = daemon
        .query_ledger(|sql| {
            let mut statement = sql.prepare(
                "SELECT promotion_cgroup_path FROM remote_dispatches WHERE promotion_cgroup_path IS NOT NULL
                 UNION SELECT sandbox_cgroup_path FROM dispatch_worktrees WHERE sandbox_cgroup_path IS NOT NULL
                 UNION SELECT sandbox_cgroup_path FROM remote_commands WHERE sandbox_cgroup_path IS NOT NULL",
            )?;
            let paths = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .map(|path| path.map(PathBuf::from))
                .collect::<Result<std::collections::HashSet<_>, _>>()?;
            Ok(paths)
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?;
    LaneLauncher::reap_orphan_git_runs(&ledgered)
        .await
        .map(drop)
}

pub const META_CUTOVER: &str = "mesh.cutover_0011";
pub const META_CUTOVER_PENDING_BOOT: &str = "mesh.cutover_pending_boot_id";
pub const META_LAST_BOOT_ID: &str = "mesh.last_boot_id";
/// Names kept per blocker class; `total` still counts every blocker.
pub const CUTOVER_LIST_CAP: usize = 32;

/// Why G4 refused to enable mesh lanes; each class names its own operator action.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CutoverRefusal {
    pub db_blockers: Vec<String>,
    pub fs_blockers: Vec<String>,
    pub unreachable_roots: Vec<String>,
    pub reboot_required: bool,
    pub total: usize,
}

impl CutoverRefusal {
    fn is_clear(&self) -> bool {
        self.total == 0
    }

    fn push(list: &mut Vec<String>, total: &mut usize, name: String) {
        *total += 1;
        if list.len() < CUTOVER_LIST_CAP {
            list.push(name);
        }
    }
}

impl std::fmt::Display for CutoverRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "mesh lanes refused: {} blocker(s) from a build before migration 0011",
            self.total
        )?;
        let classes = [
            (
                &self.db_blockers,
                "active mesh rows: finish or clear them on the previous build (wiping the work root does NOT clear them)",
            ),
            (
                &self.fs_blockers,
                "pool claims and live cgroups: wipe that work root, or end those processes",
            ),
            (
                &self.unreachable_roots,
                "recorded roots that cannot be inspected: remount them, or recreate each as an empty directory",
            ),
        ];
        for (names, action) in classes {
            if !names.is_empty() {
                writeln!(f, "- {action}:")?;
                for name in names {
                    writeln!(f, "    {name}")?;
                }
            }
        }
        if self.reboot_required {
            writeln!(
                f,
                "- earlier builds ran lanes under an unrecorded cgroup root: reboot the host once"
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for CutoverRefusal {}

const DISPATCH_TERMINAL: &str =
    "('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer')";
const LANE_TERMINAL: &str = "('returned','no_change','cancelled','expired','failed')";

fn upsert_root(
    sql: &rusqlite::Connection,
    kind: &str,
    path: &str,
    boot_id: &str,
    now_ms: i64,
) -> rusqlite::Result<()> {
    sql.execute(
        "INSERT INTO mesh_roots_seen (kind, path, boot_id, first_seen_ms, last_seen_ms)
         VALUES (?1, ?2, ?3, ?4, ?4)
         ON CONFLICT (kind, path) DO UPDATE SET boot_id = excluded.boot_id, last_seen_ms = excluded.last_seen_ms",
        params![kind, path, boot_id, now_ms],
    )
    .map(drop)
}

fn meta(sql: &rusqlite::Connection, key: &str) -> rusqlite::Result<Option<String>> {
    sql.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
        r.get(0)
    })
    .optional()
}

fn set_meta(sql: &rusqlite::Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    sql.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map(drop)
}

/// G4 reboot proof: two readable, non-empty boot ids that differ (an unreadable read proves nothing).
fn rebooted_since(seen: &str, current: &str) -> bool {
    !seen.is_empty() && !current.is_empty() && seen != current
}

fn system_boot_id() -> String {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map(|id| id.trim().to_owned())
            .unwrap_or_default()
    }
    #[cfg(not(target_os = "linux"))]
    {
        String::new()
    }
}

/// G4a boot step 2: records this process's cgroup runs root before anything is spawned under it.
pub async fn record_runs_root(daemon: &Arc<AkortDaemon>) -> Result<(), DaemonError> {
    let runs = CgroupRoot::get()?.runs.to_string_lossy().into_owned();
    let clock = daemon.mesh().clock().clone();
    commit(daemon, move |tx| {
        let (boot_id, wnow) = (clock.boot_id(), clock.now_ms());
        upsert_root(tx.sql(), "cgroup_runs", &runs, &boot_id, wnow).map_err(sql_err)
    })
    .await
}

fn db_blockers(sql: &rusqlite::Connection) -> rusqlite::Result<(Vec<String>, usize)> {
    let queries = [
        format!(
            "SELECT 'remote_dispatches ' || dispatch_id || ' (' || state || ')' FROM remote_dispatches
             WHERE state NOT IN {DISPATCH_TERMINAL}"
        ),
        format!(
            "SELECT 'dispatch_worktrees ' || dispatch_id || ' (' || state || ')' FROM dispatch_worktrees
             WHERE state NOT IN {LANE_TERMINAL}"
        ),
        "SELECT 'remote_commands ' || command_id || ' (' || state || ')' FROM remote_commands
         WHERE state IN ('exec_reserved','running')
            OR (sandbox_cgroup_path IS NOT NULL AND sandbox_exited_at_ms IS NULL)"
            .to_owned(),
    ];
    let (mut names, mut total) = (Vec::new(), 0);
    for query in queries {
        let mut stmt = sql.prepare(&query)?;
        for name in stmt.query_map([], |r| r.get::<_, String>(0))? {
            CutoverRefusal::push(&mut names, &mut total, name?);
        }
    }
    Ok((names, total))
}

struct CutoverSnapshot {
    db: (Vec<String>, usize),
    work_roots: Vec<String>,
    runs_roots: Vec<(String, String)>,
    prior_activity: bool,
    pending_boot: Option<String>,
}

fn cutover_snapshot(sql: &rusqlite::Connection) -> rusqlite::Result<CutoverSnapshot> {
    let mut roots =
        sql.prepare("SELECT kind, path, boot_id FROM mesh_roots_seen ORDER BY kind, path")?;
    let (mut work_roots, mut runs_roots) = (Vec::new(), Vec::new());
    for row in roots.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })? {
        let (kind, path, boot_id) = row?;
        match kind.as_str() {
            "work_root" => work_roots.push(path),
            _ => runs_roots.push((path, boot_id)),
        }
    }
    if let Some(current) = meta(sql, META_WORK_ROOT)?
        && !work_roots.contains(&current)
    {
        work_roots.push(current);
    }
    let prior_activity = sql.query_row(
        "SELECT EXISTS (SELECT 1 FROM quarantine_attempts) OR EXISTS (SELECT 1 FROM remote_dispatches)
             OR EXISTS (SELECT 1 FROM dispatch_worktrees) OR EXISTS (SELECT 1 FROM remote_commands)",
        [],
        |r| r.get(0),
    )?;
    Ok(CutoverSnapshot {
        db: db_blockers(sql)?,
        work_roots,
        runs_roots,
        prior_activity,
        pending_boot: meta(sql, META_CUTOVER_PENDING_BOOT)?,
    })
}

fn parent_readable(path: &Path) -> bool {
    path.parent()
        .is_some_and(|parent| std::fs::read_dir(parent).is_ok())
}

/// Check 2: claims under a work root; a root gone under a readable parent is retired.
fn inspect_work_root(root: &str, refusal: &mut CutoverRefusal) {
    let path = Path::new(root);
    match std::fs::metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && parent_readable(path) => {}
        Err(_) => CutoverRefusal::push(
            &mut refusal.unreachable_roots,
            &mut refusal.total,
            root.into(),
        ),
        Ok(_) => match super::worktree_pool::WorktreePool::claims_at(path) {
            Ok(claims) => {
                for claim in claims {
                    let name = claim.to_string_lossy().into_owned();
                    CutoverRefusal::push(&mut refusal.fs_blockers, &mut refusal.total, name);
                }
            }
            Err(_) => CutoverRefusal::push(
                &mut refusal.unreachable_roots,
                &mut refusal.total,
                root.into(),
            ),
        },
    }
}

/// Check 3: live `run-*` cgroups under a runs root of this boot; empty ones are removed.
fn inspect_runs_root(root: &str, refusal: &mut CutoverRefusal) {
    match LaneLauncher::populated_runs_at(Path::new(root)) {
        Ok(super::lane_process::RunsRoot::Retired) => {}
        Ok(super::lane_process::RunsRoot::Inspected { populated }) => {
            for cgroup in populated {
                let name = cgroup.to_string_lossy().into_owned();
                CutoverRefusal::push(&mut refusal.fs_blockers, &mut refusal.total, name);
            }
        }
        Err(_) => CutoverRefusal::push(
            &mut refusal.unreachable_roots,
            &mut refusal.total,
            root.into(),
        ),
    }
}

/// G4b: once per DB, refuses mesh lanes while any pre-0011 row, claim or live run can remain. A
/// refusal changes nothing but `rmdir` of cgroups proven empty and the pending reboot marker.
pub async fn mesh_cutover(daemon: &Arc<AkortDaemon>) -> Result<(), MeshBootError> {
    let snapshot = step(
        "cutover scan",
        daemon
            .query_ledger(|sql| {
                if meta(sql, META_CUTOVER)?.is_some() {
                    return Ok(None);
                }
                Ok(Some(cutover_snapshot(sql)?))
            })
            .await
            .map_err(|status| DaemonError::Invalid(status.message().to_owned())),
    )?;
    let Some(snapshot) = snapshot else {
        return Ok(());
    };
    let clock = daemon.mesh().clock().clone();
    let boot_id = clock.boot_id();
    let (db_names, db_total) = snapshot.db;
    let mut refusal = CutoverRefusal {
        db_blockers: db_names,
        total: db_total,
        ..Default::default()
    };
    let mut work_roots = snapshot.work_roots;
    if let Ok(current) = daemon.mesh_work_root() {
        let current = canonical(current).to_string_lossy().into_owned();
        if !work_roots.contains(&current) {
            work_roots.push(current);
        }
    }
    for root in &work_roots {
        inspect_work_root(root, &mut refusal);
    }
    let mut runs_roots = snapshot.runs_roots;
    if let Ok(current) = CgroupRoot::get() {
        let current = current.runs.to_string_lossy().into_owned();
        if !runs_roots.iter().any(|(path, _)| *path == current) {
            runs_roots.push((current, boot_id.clone()));
        }
    }
    let prior_boot_known = runs_roots
        .iter()
        .any(|(_, seen)| rebooted_since(seen, &boot_id));
    for (root, seen) in &runs_roots {
        if !rebooted_since(seen, &boot_id) {
            inspect_runs_root(root, &mut refusal);
        }
    }
    let rebooted = snapshot
        .pending_boot
        .as_deref()
        .is_some_and(|pending| rebooted_since(pending, &boot_id));
    if snapshot.prior_activity && !prior_boot_known && !rebooted {
        refusal.reboot_required = true;
        refusal.total += 1;
    }
    let pass = refusal.is_clear();
    let outcome = step(
        "cutover stamp",
        write(daemon, move |tx| {
            if !pass {
                if refusal.reboot_required {
                    set_meta(tx.sql(), META_CUTOVER_PENDING_BOOT, &boot_id).map_err(sql_err)?;
                }
                return Ok(Err(refusal));
            }
            let (names, total) = db_blockers(tx.sql()).map_err(sql_err)?;
            if total > 0 {
                return Ok(Err(CutoverRefusal {
                    db_blockers: names,
                    total,
                    ..Default::default()
                }));
            }
            let wnow = clock.now_ms();
            set_meta(tx.sql(), META_CUTOVER, &wnow.to_string()).map_err(sql_err)?;
            tx.sql()
                .execute(
                    "DELETE FROM meta WHERE key = ?1",
                    params![META_CUTOVER_PENDING_BOOT],
                )
                .map_err(sql_err)?;
            Ok(Ok(()))
        })
        .await
        .and_then(|decided| decided.map_err(rejected)),
    )?;
    outcome.map_err(MeshBootError::Cutover)
}

/// Dispatch bundle chunks as produced by the chunker, in order, first chunk carrying the signed metadata.
pub type BundleChunkStream = tokio_stream::wrappers::ReceiverStream<v1::BundleChunk>;

/// Every origin→peer dispatch RPC; production is [`MeshOriginLink`], gates wrap it to delay or hold replies.
pub trait OriginLink: Send + Sync {
    fn negotiate<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::NegotiateBundleRefsRequest,
    ) -> Io<'a, Result<v1::NegotiateBundleRefsResponse, Status>>;
    fn stream_bundle<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        chunks: BundleChunkStream,
    ) -> Io<'a, Result<v1::BundleReceipt, Status>>;
    fn start<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::StartRemoteLaneRequest,
    ) -> Io<'a, Result<v1::Receipt, Status>>;
    /// The receipt and the Noise static of the authenticated session that answered it.
    fn cancel<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::CancelDispatchRequest,
    ) -> Io<'a, Result<(v1::Receipt, [u8; 32]), Status>>;
    fn renew<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::RenewDispatchLeaseRequest,
    ) -> Io<'a, Result<v1::Receipt, Status>>;
}

/// The pinned peer session from `peer_router`, each call bounded by its deadline.
pub struct MeshOriginLink;

async fn bounded<T>(
    deadline: Duration,
    call: impl std::future::Future<Output = Result<T, Status>>,
) -> Result<T, Status> {
    tokio::time::timeout(deadline, call)
        .await
        .unwrap_or_else(|_| Err(Status::deadline_exceeded("peer dispatch RPC deadline")))
}

impl OriginLink for MeshOriginLink {
    fn negotiate<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::NegotiateBundleRefsRequest,
    ) -> Io<'a, Result<v1::NegotiateBundleRefsResponse, Status>> {
        Box::pin(bounded(PEER_RPC_DEADLINE, async move {
            let mut client = super::peer_router::peer_client(daemon, peer).await?;
            after_call(daemon, peer, client.negotiate_bundle_refs(request).await)
        }))
    }

    fn stream_bundle<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        chunks: BundleChunkStream,
    ) -> Io<'a, Result<v1::BundleReceipt, Status>> {
        Box::pin(bounded(UPLOAD_DEADLINE, async move {
            let mut client = super::peer_router::peer_client(daemon, peer).await?;
            after_call(daemon, peer, client.stream_git_bundle(chunks).await)
        }))
    }

    fn start<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::StartRemoteLaneRequest,
    ) -> Io<'a, Result<v1::Receipt, Status>> {
        Box::pin(bounded(PEER_RPC_DEADLINE, async move {
            let mut client = super::peer_router::peer_client(daemon, peer).await?;
            after_call(daemon, peer, client.start_remote_lane(request).await)
        }))
    }

    fn cancel<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::CancelDispatchRequest,
    ) -> Io<'a, Result<(v1::Receipt, [u8; 32]), Status>> {
        Box::pin(bounded(PEER_RPC_DEADLINE, async move {
            let session = super::peer_router::peer_session(daemon, peer).await?;
            let noise = session
                .ctx
                .mesh_peer
                .as_ref()
                .map(|answered| answered.noise_static)
                .ok_or_else(|| Status::unavailable("peer session is not authenticated"))?;
            let receipt = after_call(
                daemon,
                peer,
                session.client().cancel_dispatch(request).await,
            )?;
            Ok((receipt, noise))
        }))
    }

    fn renew<'a>(
        &'a self,
        daemon: &'a Arc<AkortDaemon>,
        peer: &'a str,
        request: v1::RenewDispatchLeaseRequest,
    ) -> Io<'a, Result<v1::Receipt, Status>> {
        Box::pin(bounded(PEER_RPC_DEADLINE, async move {
            let mut client = super::peer_router::peer_client(daemon, peer).await?;
            after_call(daemon, peer, client.renew_dispatch_lease(request).await)
        }))
    }
}

/// `meta` keys the boot writer fills from `DaemonConfig.mesh_work_root`, so the sync writer can
/// re-check a worktree against both roots without a daemon handle.
pub const META_STATE_ROOT: &str = "mesh.state_root";
pub const META_WORK_ROOT: &str = "mesh.work_root";

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn overlaps(path: &Path, roots: &[PathBuf]) -> bool {
    roots
        .iter()
        .any(|root| path.starts_with(root) || root.starts_with(path))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn checked(id: &str) -> Result<&str, DaemonError> {
    valid_id(id)
        .then_some(id)
        .ok_or_else(|| DaemonError::Invalid(format!("invalid id {id:?}")))
}

/// Boot writer: records (or, without a work root, clears) the roots `worktree_hygiene` re-checks, and
/// keeps every work root ever used in `mesh_roots_seen` (G4a) so the cutover can inspect it.
pub fn record_roots(
    tx: &mut Tx,
    state_dir: &Path,
    work_root: Option<&Path>,
) -> Result<(), Rejection> {
    let now_ms = tx.now.timestamp_millis();
    let boot_id = system_boot_id();
    let sql = tx.sql();
    if let Some(previous) = meta(sql, META_WORK_ROOT).map_err(sql_err)? {
        let last_boot = meta(sql, META_LAST_BOOT_ID).map_err(sql_err)?;
        upsert_root(
            sql,
            "work_root",
            &previous,
            last_boot.as_deref().unwrap_or(""),
            now_ms,
        )
        .map_err(sql_err)?;
    }
    if let Some(root) = work_root {
        let root = canonical(root);
        upsert_root(sql, "work_root", &root.to_string_lossy(), &boot_id, now_ms)
            .map_err(sql_err)?;
    }
    set_meta(sql, META_LAST_BOOT_ID, &boot_id).map_err(sql_err)?;
    for (key, root) in [
        (META_STATE_ROOT, work_root.map(|_| canonical(state_dir))),
        (META_WORK_ROOT, work_root.map(canonical)),
    ] {
        match root {
            Some(root) => tx.sql().execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![key, root.to_string_lossy()],
            ),
            None => tx
                .sql()
                .execute("DELETE FROM meta WHERE key = ?1", params![key]),
        }
        .map_err(sql_err)?;
    }
    Ok(())
}

/// The Pattern A on-disk layout: a pure function of `mesh_work_root` and ids, shared by origin and peer.
/// Ids must be `[A-Za-z0-9_-]{1,128}`; anything else is refused, so no path can escape the root.
///
/// ```text
/// <work_root>/ro/                                  read-only HOME/XDG for contained git
/// <work_root>/scratch/                             writable scratch for read-only queries
/// <work_root>/mirrors/<repo_id>.git                peer mirror (one per repo)
/// <work_root>/pools/<repo_id>/<trust_profile>/     peer worktree pool root
/// <work_root>/imp/<repo_id>.git                    origin private return import
/// <work_root>/q/<dispatch_id>/<attempt_id>/        quarantine attempt (both directions)
/// <work_root>/wip/<dispatch_id>/                   origin WIP capture
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneLayout {
    pub work_root: PathBuf,
}

impl LaneLayout {
    /// Canonical, so every derived path (mirror alternates included) matches what bwrap binds.
    pub fn new(work_root: &Path) -> Result<Self, DaemonError> {
        std::fs::create_dir_all(work_root)?;
        Ok(Self {
            work_root: std::fs::canonicalize(work_root)?,
        })
    }

    pub fn ro_dir(&self) -> PathBuf {
        self.work_root.join("ro")
    }

    pub fn scratch(&self) -> PathBuf {
        self.work_root.join("scratch")
    }

    /// Per-origin, so a peer only ever negotiates against objects that origin itself sent.
    pub fn mirror(&self, origin_env_id: &str, repo_id: &str) -> Result<PathBuf, DaemonError> {
        Ok(self
            .work_root
            .join("mirrors")
            .join(checked(origin_env_id)?)
            .join(format!("{}.git", checked(repo_id)?)))
    }

    pub fn pool_root(&self, repo_id: &str, trust_profile: &str) -> Result<PathBuf, DaemonError> {
        Ok(self
            .work_root
            .join("pools")
            .join(checked(repo_id)?)
            .join(checked(trust_profile)?))
    }

    /// Keyed by the user repo's common dir, not `repo_id`: two repos never share an import root (#13).
    pub fn import_repo(&self, repo_common_dir: &Path) -> Result<PathBuf, DaemonError> {
        use sha2::Digest;
        let key = sha2::Sha256::digest(repo_common_dir.as_os_str().as_encoded_bytes());
        Ok(self
            .work_root
            .join("imp")
            .join(format!("{}.git", &hex::encode(key)[..32])))
    }

    /// The private destination-closure probe of one dispatch's claimed return.
    pub fn closure_dir(&self, dispatch_id: &str) -> Result<PathBuf, DaemonError> {
        Ok(self.work_root.join("closure").join(checked(dispatch_id)?))
    }

    pub fn attempt_dir(&self, dispatch_id: &str, attempt_id: &str) -> Result<PathBuf, DaemonError> {
        Ok(self
            .work_root
            .join("q")
            .join(checked(dispatch_id)?)
            .join(checked(attempt_id)?))
    }

    pub fn wip_dir(&self, dispatch_id: &str) -> Result<PathBuf, DaemonError> {
        Ok(self.work_root.join("wip").join(checked(dispatch_id)?))
    }
}

/// The long-lived context of Pattern A on this host: the daemon, its contained-git sandbox and layout.
pub struct DispatchHost {
    pub daemon: Arc<AkortDaemon>,
    pub sandbox: GitSandbox,
    pub launcher: LaneLauncher,
    pub layout: LaneLayout,
    pub lease: Duration,
}

impl DispatchHost {
    /// From `--mesh-lanes` (cgroup delegation) and `DaemonConfig.mesh_work_root`; `Containment` otherwise.
    pub fn new(daemon: &Arc<AkortDaemon>, launcher: LaneLauncher) -> Result<Self, DaemonError> {
        CgroupRoot::get()?;
        let layout = LaneLayout::new(daemon.mesh_work_root()?)?;
        std::fs::create_dir_all(layout.ro_dir())?;
        let sandbox = GitSandbox::new(
            crate::containment::ContainmentPolicy::new(),
            daemon.state_dir(),
            launcher.clone(),
            daemon.mesh().clock().clone(),
        )?;
        Ok(Self {
            daemon: daemon.clone(),
            sandbox,
            launcher,
            layout,
            lease: DEFAULT_LEASE,
        })
    }

    /// The production host: this executable is the lane shim.
    pub fn for_daemon(daemon: &Arc<AkortDaemon>) -> Result<Self, DaemonError> {
        Self::new(daemon, LaneLauncher::new(daemon.mesh())?)
    }

    pub fn quarantine(&self) -> Quarantine {
        Quarantine {
            sandbox: self.sandbox.clone(),
            runtime: self.daemon.mesh().runtime().clone(),
            ledger: self.daemon.clone(),
            limits: QuarantineLimits::default(),
        }
    }

    /// An Akort-owned bare repo (mirror or `<imp>.git`), created with Akort's config on first use.
    pub fn owned_repo(
        &self,
        git_dir: &Path,
        alternates: Vec<PathBuf>,
    ) -> Result<ContainedGit, DaemonError> {
        std::fs::create_dir_all(git_dir)?;
        let git = ContainedGit::private(&self.sandbox, git_dir, git_dir, &self.layout.ro_dir())
            .with_alternates(alternates);
        git.init()?;
        Ok(git)
    }

    fn promoter(&self) -> Promoter {
        Promoter {
            daemon: self.daemon.clone(),
            sandbox: self.sandbox.clone(),
            launcher: self.launcher.clone(),
            ro_dir: self.layout.ro_dir(),
            scratch: self.layout.scratch(),
        }
    }
}

/// One `remote_dispatches` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchRow {
    pub dispatch_id: String,
    pub mission_id: String,
    pub lane_id: String,
    pub agent_id: String,
    pub peer_env_id: String,
    pub owner_epoch: u64,
    pub fence: u64,
    pub base_sha: String,
    pub dispatched_sha: String,
    pub result_head_sha: Option<String>,
    pub state: DispatchState,
    pub cancel_requested: bool,
    pub repo_id: Option<String>,
    pub trust_profile: Option<String>,
    pub lease_expires_at_ms: i64,
    pub worktree_path: Option<String>,
    pub include_untracked: bool,
    pub cancel_origin: Option<String>,
    pub return_id: Option<String>,
    pub return_attempt_id: Option<String>,
    pub repo_common_dir: Option<String>,
    pub promotion_state: PromotionState,
    pub failure_reason: Option<String>,
}

pub fn load_dispatch(
    sql: &rusqlite::Connection,
    dispatch_id: &str,
) -> rusqlite::Result<Option<DispatchRow>> {
    sql.query_row(
        "SELECT dispatch_id, mission_id, lane_id, agent_id, peer_env_id, owner_epoch, dispatch_fence,
                base_sha, dispatched_sha, result_head_sha, state, cancel_requested, repo_id,
                trust_profile, lease_expires_at, worktree_path, include_untracked, cancel_origin,
                return_id, return_attempt_id, repo_common_dir, promotion_state, failure_reason
         FROM remote_dispatches WHERE dispatch_id = ?1",
        params![dispatch_id],
        |r| {
            let state: String = r.get(10)?;
            Ok(DispatchRow {
                dispatch_id: r.get(0)?,
                mission_id: r.get(1)?,
                lane_id: r.get(2)?,
                agent_id: r.get(3)?,
                peer_env_id: r.get(4)?,
                owner_epoch: r.get::<_, i64>(5)? as u64,
                fence: r.get::<_, i64>(6)? as u64,
                base_sha: r.get(7)?,
                dispatched_sha: r.get(8)?,
                result_head_sha: r.get(9)?,
                state: DispatchState::parse(&state).unwrap_or(DispatchState::Failed),
                cancel_requested: r.get::<_, i64>(11)? != 0,
                repo_id: r.get(12)?,
                trust_profile: r.get(13)?,
                lease_expires_at_ms: r.get(14)?,
                worktree_path: r.get(15)?,
                include_untracked: r.get::<_, i64>(16)? != 0,
                cancel_origin: r.get(17)?,
                return_id: r.get(18)?,
                return_attempt_id: r.get(19)?,
                repo_common_dir: r.get(20)?,
                promotion_state: PromotionState::parse(&r.get::<_, String>(21)?)
                    .unwrap_or(PromotionState::None),
                failure_reason: r.get(22)?,
            })
        },
    )
    .optional()
}

fn sql_err(_: rusqlite::Error) -> Rejection {
    issue(IssueCode::Unsupported)
}

fn stale() -> Rejection {
    issue(IssueCode::RevisionConflict)
}

fn row(tx: &Tx, dispatch_id: &str) -> Result<DispatchRow, Rejection> {
    load_dispatch(tx.sql(), dispatch_id)
        .map_err(sql_err)?
        .ok_or_else(|| issue(IssueCode::NotFound))
}

/// Moves `row` to `to` only if it is still in its loaded state and fence.
fn transition(tx: &Tx, row: &DispatchRow, to: DispatchState) -> Result<(), Rejection> {
    if !can_transition(row.state, to).unwrap_or(false) {
        return Err(issue(IssueCode::GateBlocked));
    }
    let moved = tx
        .sql()
        .execute(
            "UPDATE remote_dispatches SET state = ?3, updated_cursor = ?5
             WHERE dispatch_id = ?1 AND state = ?2 AND dispatch_fence = ?4",
            params![
                row.dispatch_id,
                row.state.as_str(),
                to.as_str(),
                row.fence as i64,
                tx.next_cursor as i64
            ],
        )
        .map_err(sql_err)?;
    if moved == 1 { Ok(()) } else { Err(stale()) }
}

/// A user cancel; `abort_start` records the origin's own reasons itself.
fn set_cancel_requested(tx: &Tx, dispatch_id: &str) -> Result<(), Rejection> {
    tx.sql()
        .execute(
            "UPDATE remote_dispatches SET cancel_requested = 1, cancel_origin = COALESCE(cancel_origin, 'user')
             WHERE dispatch_id = ?1",
            params![dispatch_id],
        )
        .map_err(sql_err)
        .map(drop)
}

/// The inputs of a new Staging row; the ledger route and the async pipeline share it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Begin {
    pub mission_id: String,
    pub lane_id: String,
    /// Empty when the request names no agent (`meta.target.entity_id` unset).
    pub agent_id: String,
    pub peer_env_id: String,
    pub repo_id: String,
    pub trust_profile: String,
    /// Must already be its own realpath: an existing worktree toplevel outside both roots.
    pub worktree_path: String,
    pub include_untracked: bool,
    pub lease_expires_at_ms: i64,
}

impl Begin {
    /// The `DispatchBranchRequest` wire: lane = `meta.target.{mission_id, node_id}`, agent = `entity_id`.
    pub fn from_request(request: &v1::DispatchBranchRequest, lease_expires_at_ms: i64) -> Self {
        let target = request.meta.as_ref().and_then(|meta| meta.target.as_ref());
        let field = |pick: fn(&v1::Target) -> &Option<String>| {
            target
                .and_then(|target| pick(target).clone())
                .unwrap_or_default()
        };
        Self {
            mission_id: field(|t| &t.mission_id),
            lane_id: field(|t| &t.node_id),
            agent_id: field(|t| &t.entity_id),
            peer_env_id: request.peer_env_id.clone(),
            repo_id: request.repo_id.clone(),
            trust_profile: request.trust_profile.clone(),
            worktree_path: request.worktree_path.clone(),
            include_untracked: request.include_untracked,
            lease_expires_at_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Begun {
    pub dispatch_id: String,
    pub fence: u64,
    pub owner_epoch: u64,
}

/// The writer's worktree check: absolute, its own realpath, a directory outside this environment's
/// state dir and work root, and a worktree toplevel (`.git` resolves).
fn worktree_hygiene(tx: &Tx, raw: &str) -> Result<(), Rejection> {
    let path = Path::new(raw);
    if raw.is_empty() || !path.is_absolute() {
        return Err(issue(IssueCode::InvalidArgument));
    }
    if std::fs::canonicalize(path).ok().as_deref() != Some(path) || !path.is_dir() {
        return Err(issue(IssueCode::InvalidArgument));
    }
    let mut roots = Vec::with_capacity(2);
    for key in [META_STATE_ROOT, META_WORK_ROOT] {
        let root: Option<String> = tx
            .sql()
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()
            .map_err(sql_err)?;
        roots.push(PathBuf::from(
            root.ok_or_else(|| issue(IssueCode::GateBlocked))?,
        ));
    }
    if overlaps(path, &roots) {
        return Err(issue(IssueCode::PermissionDenied));
    }
    bundle::resolve_git_dir(path).map_err(|_| issue(IssueCode::InvalidArgument))?;
    Ok(())
}

/// The `DispatchBranchRequest` ledger decide: GATE_BLOCKED until [`origin_ready`], then
/// [`begin_dispatch`] with `lease_expires_at = wnow + lease`.
pub fn route_dispatch_branch(
    tx: &mut Tx,
    request: &v1::DispatchBranchRequest,
) -> Result<Begun, Rejection> {
    let dispatcher = dispatcher(tx.env)
        .filter(|dispatcher| dispatcher.is_ready())
        .ok_or_else(|| issue(IssueCode::GateBlocked))?;
    let wnow = dispatcher.now();
    let lease = wnow.saturating_add(ms(dispatcher.config.lease));
    begin_dispatch(tx, &Begin::from_request(request, lease))
}

/// The active-row cap, S8 both guards, a pinned live peer, this host owning the mission; commits the
/// `staging` row with the lane's next fence before any git or network I/O.
pub fn begin_dispatch(tx: &mut Tx, begin: &Begin) -> Result<Begun, Rejection> {
    if [
        &begin.mission_id,
        &begin.lane_id,
        &begin.peer_env_id,
        &begin.repo_id,
        &begin.trust_profile,
    ]
    .iter()
    .any(|field| field.is_empty())
        || !valid_id(&begin.repo_id)
    {
        return Err(issue(IssueCode::InvalidArgument));
    }
    let mission = tx
        .internal_ref()
        .missions
        .get(&begin.mission_id)
        .cloned()
        .ok_or_else(|| issue(IssueCode::NotFound))?;
    if mission.owner_environment_id != tx.env || begin.peer_env_id == tx.env {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let active: i64 = tx
        .sql()
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM remote_dispatches WHERE state NOT IN {DISPATCH_TERMINAL}"
            ),
            [],
            |r| r.get(0),
        )
        .map_err(sql_err)?;
    if usize::try_from(active).unwrap_or(usize::MAX) >= MAX_ACTIVE_DISPATCHES {
        return Err(issue(IssueCode::GateBlocked));
    }
    worktree_hygiene(tx, &begin.worktree_path)?;
    let pinned: Option<bool> = tx
        .sql()
        .query_row(
            "SELECT revoked FROM mesh_peer_pins WHERE env_id = ?1",
            params![begin.peer_env_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err)?;
    if pinned != Some(false) {
        return Err(issue(IssueCode::PermissionDenied));
    }
    interlock::ownership_settled(tx, &begin.mission_id, Some(&begin.lane_id))?;
    let fence: i64 = tx
        .sql()
        .query_row(
            "SELECT COALESCE(MAX(dispatch_fence), 0) + 1 FROM remote_dispatches
             WHERE mission_id = ?1 AND lane_id = ?2",
            params![begin.mission_id, begin.lane_id],
            |r| r.get(0),
        )
        .map_err(sql_err)?;
    let dispatch_id = uuid::Uuid::now_v7().simple().to_string();
    tx.sql()
        .execute(
            "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id,
               owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state,
               repo_id, trust_profile, worktree_path, updated_cursor, include_untracked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '', '', ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                dispatch_id,
                begin.mission_id,
                begin.lane_id,
                begin.agent_id,
                begin.peer_env_id,
                mission.owner_epoch as i64,
                fence,
                begin.lease_expires_at_ms,
                DispatchState::Staging.as_str(),
                begin.repo_id,
                begin.trust_profile,
                begin.worktree_path,
                tx.next_cursor as i64,
                begin.include_untracked
            ],
        )
        .map_err(sql_err)?;
    Ok(Begun {
        dispatch_id,
        fence: fence as u64,
        owner_epoch: mission.owner_epoch,
    })
}

fn record_snapshot(
    tx: &mut Tx,
    dispatch_id: &str,
    fence: u64,
    base: &str,
    tip: &str,
) -> Result<(), Rejection> {
    let current = row(tx, dispatch_id)?;
    if current.state != DispatchState::Staging || current.fence != fence {
        return Err(stale());
    }
    tx.sql()
        .execute(
            "UPDATE remote_dispatches SET base_sha = ?2, dispatched_sha = ?3 WHERE dispatch_id = ?1",
            params![dispatch_id, base, tip],
        )
        .map_err(sql_err)
        .map(drop)
}

/// The `StartRemoteLane` commit: S9 dispatch credentials and the exact Start bytes every send replays.
pub fn commit_start(
    tx: &mut Tx,
    dispatch_id: &str,
    fence: u64,
    attempt_id: &str,
    staging_ref: &str,
    now_ms: i64,
) -> Result<v1::StartRemoteLaneRequest, Rejection> {
    let current = row(tx, dispatch_id)?;
    if current.state != DispatchState::Staging || current.fence != fence || current.cancel_requested
    {
        return Err(stale());
    }
    credentials::register_dispatch_credentials(
        tx,
        dispatch_id,
        &current.peer_env_id,
        None,
        now_ms,
    )?;
    let request = v1::StartRemoteLaneRequest {
        meta: Some(peer_meta(tx.env, &current.peer_env_id)),
        dispatch_id: dispatch_id.to_owned(),
        lane_id: current.lane_id.clone(),
        repo_id: current.repo_id.clone().unwrap_or_default(),
        attempt_id: attempt_id.to_owned(),
        staging_ref: staging_ref.to_owned(),
        tip_sha: current.dispatched_sha.clone(),
        owner_epoch: current.owner_epoch,
        dispatch_fence: fence,
        trust_profile: current.trust_profile.clone().unwrap_or_default(),
        lease_expires_at: timestamp(current.lease_expires_at_ms),
    };
    tx.sql()
        .execute(
            "UPDATE remote_dispatches SET attempt_id = ?2, staging_ref = ?3, start_request = ?4
             WHERE dispatch_id = ?1",
            params![
                dispatch_id,
                attempt_id,
                staging_ref,
                prost::Message::encode_to_vec(&request)
            ],
        )
        .map_err(sql_err)?;
    transition(tx, &current, DispatchState::Dispatched)?;
    Ok(request)
}

/// The peer's OK to Start; a late reply after [`abort_start`] matches no row.
pub fn ack_start(tx: &mut Tx, dispatch_id: &str, fence: u64, wnow: i64) -> Result<bool, Rejection> {
    tx.sql()
        .execute(
            "UPDATE remote_dispatches SET start_acked_at_ms = ?3
             WHERE dispatch_id = ?1 AND dispatch_fence = ?2 AND state = 'dispatched'
               AND start_acked_at_ms IS NULL",
            params![dispatch_id, fence as i64, wnow],
        )
        .map(|n| n == 1)
        .map_err(sql_err)
}

/// Why the origin itself asked an unacked Start to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOrigin {
    StartRefused,
    StartExpired,
}

impl CancelOrigin {
    fn as_str(self) -> &'static str {
        match self {
            Self::StartRefused => "start_refused",
            Self::StartExpired => "start_expired",
        }
    }
}

/// `dispatched → cancel_requested` for an unacked Start: refused, or its lease passed at `wnow`.
pub fn abort_start(
    tx: &mut Tx,
    dispatch_id: &str,
    fence: u64,
    origin: CancelOrigin,
    wnow: i64,
) -> Result<bool, Rejection> {
    tx.sql()
        .execute(
            "UPDATE remote_dispatches
             SET state = 'cancel_requested', cancel_requested = 1, cancel_origin = ?3, updated_cursor = ?5
             WHERE dispatch_id = ?1 AND dispatch_fence = ?2 AND state = 'dispatched'
               AND start_acked_at_ms IS NULL AND (?3 = 'start_refused' OR lease_expires_at <= ?4)",
            params![
                dispatch_id,
                fence as i64,
                origin.as_str(),
                wnow,
                tx.next_cursor as i64
            ],
        )
        .map(|n| n == 1)
        .map_err(sql_err)
}

/// §2.6 writer-clock rule: an OK renewal never revives a lease that already lapsed at `wnow`.
pub fn persist_renewal(
    tx: &mut Tx,
    dispatch_id: &str,
    fence: u64,
    requested: i64,
    wnow: i64,
) -> Result<bool, Rejection> {
    tx.sql()
        .execute(
            "UPDATE remote_dispatches SET lease_expires_at = MAX(lease_expires_at, ?3)
             WHERE dispatch_id = ?1 AND dispatch_fence = ?2 AND state IN ('dispatched','running')
               AND lease_expires_at > ?4",
            params![dispatch_id, fence as i64, requested, wnow],
        )
        .map(|n| n == 1)
        .map_err(sql_err)
}

/// Pre-Start failures only (E1): a row whose Start was committed is never failed here.
fn mark_failed(tx: &mut Tx, dispatch_id: &str, fence: u64) -> Result<(), Rejection> {
    tx.sql()
        .execute(
            "UPDATE remote_dispatches SET state = 'failed', updated_cursor = ?3
             WHERE dispatch_id = ?1 AND dispatch_fence = ?2 AND state = 'staging'
               AND start_request IS NULL",
            params![dispatch_id, fence as i64, tx.next_cursor as i64],
        )
        .map(drop)
        .map_err(sql_err)
}

fn mark_stale_peer(tx: &mut Tx, dispatch_id: &str, now_ms: i64) -> Result<(), Rejection> {
    tx.sql()
        .execute(
            "UPDATE remote_dispatches SET stale_since_ms = COALESCE(stale_since_ms, ?2) WHERE dispatch_id = ?1",
            params![dispatch_id, now_ms],
        )
        .map_err(sql_err)
        .map(drop)
}

async fn write<R: Send + 'static>(
    daemon: &AkortDaemon,
    decide: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
) -> Result<Result<R, Rejection>, DaemonError> {
    daemon
        .host(decide)
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))
}

fn rejected(rejection: Rejection) -> DaemonError {
    let code = rejection
        .code()
        .map_or("ISSUE_CODE_UNKNOWN", |code| code.as_str_name());
    DaemonError::Invalid(format!("dispatch rejected: {code}"))
}

async fn commit<R: Send + 'static>(
    daemon: &AkortDaemon,
    decide: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
) -> Result<R, DaemonError> {
    write(daemon, decide).await?.map_err(rejected)
}

/// How a peer RPC failed: UNAVAILABLE is an offline peer, PERMISSION_DENIED a fence or orphan verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerVerdict {
    Offline,
    Fenced,
    Failed,
}

pub fn classify(status: &Status) -> PeerVerdict {
    match status.code() {
        Code::Unavailable => PeerVerdict::Offline,
        Code::PermissionDenied => PeerVerdict::Fenced,
        _ => PeerVerdict::Failed,
    }
}

fn peer_error(env_id: &str, status: &Status) -> DaemonError {
    DaemonError::Invalid(format!(
        "peer {env_id}: {:?}: {}",
        status.code(),
        status.message()
    ))
}

/// A peer call's result; UNAVAILABLE also drops the cached session so the next call redials.
fn after_call<T>(
    daemon: &AkortDaemon,
    env_id: &str,
    result: Result<tonic::Response<T>, Status>,
) -> Result<T, Status> {
    result
        .map(tonic::Response::into_inner)
        .inspect_err(|status| {
            if classify(status) == PeerVerdict::Offline {
                daemon.mesh().peer_router().invalidate(env_id);
            }
        })
}

fn peer_meta(origin_env_id: &str, peer_env_id: &str) -> v1::CommandMeta {
    v1::CommandMeta {
        client_request_id: uuid::Uuid::now_v7().to_string(),
        device_id: format!("{PEER_DEVICE_PREFIX}{origin_env_id}"),
        target: Some(v1::Target {
            environment_id: peer_env_id.to_owned(),
            ..Default::default()
        }),
        expected_revision: 0,
    }
}

fn timestamp(ms: i64) -> Option<prost_types::Timestamp> {
    canon::timestamp_from_ms(u64::try_from(ms).unwrap_or(0)).ok()
}

/// The dispatch's worktree as persisted on its row, so restart and recovery use the same path.
pub async fn resolve_dispatch_worktree(
    daemon: &AkortDaemon,
    dispatch_id: &str,
) -> Result<PathBuf, DaemonError> {
    resolve_worktree(&load_row(daemon, dispatch_id).await?)
}

fn resolve_worktree(row: &DispatchRow) -> Result<PathBuf, DaemonError> {
    row.worktree_path
        .as_deref()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            DaemonError::Invalid(format!("dispatch {} has no worktree", row.dispatch_id))
        })
}

/// The user repo's common git dir behind a worktree (linked worktrees point at it via `commondir`).
fn repo_common_dir(worktree: &Path) -> Result<PathBuf, DaemonError> {
    let git_dir = bundle::resolve_git_dir(worktree)?;
    match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(common) => Ok(std::fs::canonicalize(git_dir.join(common.trim()))?),
        Err(_) => Ok(git_dir),
    }
}

struct WipBundleOut {
    bundle: Option<PathBuf>,
    metadata: v1::bundle_chunk::Metadata,
    dispatch_id: String,
    plan: BundlePlan,
}

/// 64 KiB chunks off a blocking reader; the first carries the signed metadata.
fn chunk_stream(out: &WipBundleOut) -> Result<BundleChunkStream, DaemonError> {
    let (sender, receiver) = tokio::sync::mpsc::channel(4);
    match &out.bundle {
        None => {
            let chunk = v1::BundleChunk {
                dispatch_id: out.dispatch_id.clone(),
                ordinal: 0,
                data: Vec::new(),
                final_chunk: true,
                metadata: Some(out.metadata.clone()),
            };
            sender
                .try_send(chunk)
                .map_err(|_| DaemonError::Invalid("bundle channel closed".into()))?;
        }
        Some(path) => {
            let chunks = bundle::chunks(path, &out.dispatch_id, Some(out.metadata.clone()))?;
            tokio::task::spawn_blocking(move || {
                for chunk in chunks {
                    let Ok(chunk) = chunk else { return };
                    if sender.blocking_send(chunk).is_err() {
                        return;
                    }
                }
            });
        }
    }
    Ok(tokio_stream::wrappers::ReceiverStream::new(receiver))
}

/// What `cancel` decided inside the writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelPlan {
    /// Settled locally (Staging never reached the peer, or already fenced or terminal).
    Settled(DispatchState),
    /// The peer must quiesce and answer with a `CancelAck`.
    NotifyPeer { peer_env_id: String, fence: u64 },
}

pub fn cancel_in_tx(tx: &mut Tx, dispatch_id: &str, fence: u64) -> Result<CancelPlan, Rejection> {
    let current = row(tx, dispatch_id)?;
    if current.fence != fence {
        return Err(stale());
    }
    match current.state {
        DispatchState::Staging => {
            set_cancel_requested(tx, dispatch_id)?;
            transition(tx, &current, DispatchState::Cancelled)?;
            Ok(CancelPlan::Settled(DispatchState::Cancelled))
        }
        DispatchState::Dispatched | DispatchState::Running | DispatchState::Completing => {
            set_cancel_requested(tx, dispatch_id)?;
            transition(tx, &current, DispatchState::CancelRequested)?;
            Ok(CancelPlan::NotifyPeer {
                peer_env_id: current.peer_env_id,
                fence,
            })
        }
        DispatchState::CancelRequested => Ok(CancelPlan::NotifyPeer {
            peer_env_id: current.peer_env_id,
            fence,
        }),
        state => Ok(CancelPlan::Settled(state)),
    }
}

fn receipt(
    meta: Option<&v1::CommandMeta>,
    phase: v1::ReceiptPhase,
    result: Option<v1::Ref>,
) -> v1::Receipt {
    v1::Receipt {
        client_request_id: meta
            .map(|meta| meta.client_request_id.clone())
            .unwrap_or_default(),
        target: meta.and_then(|meta| meta.target.clone()),
        phase: Some(phase as i32),
        result,
        ..Default::default()
    }
}

fn dispatch_ref(daemon: &AkortDaemon, dispatch_id: &str, fence: u64) -> v1::Ref {
    v1::Ref {
        kind: "remote_dispatches".into(),
        id: dispatch_id.to_owned(),
        revision: fence,
        environment_id: daemon.environment_id().to_owned(),
    }
}

/// Origin-local entry (owner/agent, not the peer RPC; the peer's `CancelDispatch` handler is `peer_lane`):
/// commits `cancel_requested`; the dispatcher's cancel worker sends `CancelDispatch` until E3 lands.
pub async fn cancel_dispatch(
    daemon: &Arc<AkortDaemon>,
    request: v1::CancelDispatchRequest,
) -> Result<v1::Receipt, DaemonError> {
    let (id, fence) = (request.dispatch_id.clone(), request.dispatch_fence);
    let plan = commit(daemon, move |tx| cancel_in_tx(tx, &id, fence)).await?;
    let result = Some(dispatch_ref(daemon, &request.dispatch_id, fence));
    let phase = match plan {
        CancelPlan::Settled(_) => v1::ReceiptPhase::Completed,
        CancelPlan::NotifyPeer { .. } => {
            sweep(daemon.environment_id());
            v1::ReceiptPhase::Accepted
        }
    };
    Ok(receipt(request.meta.as_ref(), phase, result))
}

/// `PendingCredentialExpiry` settles only once no dispatch credential is live: `cancelled` on exit proof
/// (E3), else `dispatch_orphaned_on_offline_peer` once the operator confirmed (E4).
fn settle_fenced(
    tx: &Tx,
    current: &DispatchRow,
    operator_confirmed: bool,
    now_ms: i64,
) -> Result<DispatchState, Rejection> {
    let outstanding =
        credentials::outstanding_dispatch_credentials(tx.sql(), &current.dispatch_id, now_ms)
            .map_err(sql_err)?;
    if !outstanding.is_empty() {
        return Ok(current.state);
    }
    let proven: Option<i64> = tx
        .sql()
        .query_row(
            "SELECT peer_exit_proven_at_ms FROM remote_dispatches WHERE dispatch_id = ?1",
            params![current.dispatch_id],
            |r| r.get(0),
        )
        .map_err(sql_err)?;
    if proven.is_some() {
        transition(tx, current, DispatchState::Cancelled)?;
        return Ok(DispatchState::Cancelled);
    }
    if operator_confirmed {
        tx.sql()
            .execute(
                "UPDATE remote_dispatches SET operator_confirmed_at_ms = COALESCE(operator_confirmed_at_ms, ?2)
                 WHERE dispatch_id = ?1",
                params![current.dispatch_id, now_ms],
            )
            .map_err(sql_err)?;
        transition(tx, current, DispatchState::DispatchOrphanedOnOfflinePeer)?;
        return Ok(DispatchState::DispatchOrphanedOnOfflinePeer);
    }
    Ok(current.state)
}

/// S8: only `promotion_reserved`; advances the fence and parks an active dispatch in
/// `PendingCredentialExpiry` in the same transaction. A repeat call on a parked dispatch re-checks it.
/// Returns the resulting state and the committed fence.
pub fn force_fence_in_tx(
    tx: &mut Tx,
    dispatch_id: &str,
    fence: u64,
    operator_confirmed: bool,
    now_ms: i64,
) -> Result<(DispatchState, u64), Rejection> {
    let current = row(tx, dispatch_id)?;
    interlock::promotion_reserved(tx, &current.mission_id, Some(&current.lane_id))?;
    if current.fence != fence {
        return Err(stale());
    }
    if current.state == DispatchState::PendingCredentialExpiry {
        return Ok((
            settle_fenced(tx, &current, operator_confirmed, now_ms)?,
            current.fence,
        ));
    }
    if !current.state.is_active() {
        return Err(issue(IssueCode::GateBlocked));
    }
    let advanced = fence + 1;
    tx.sql()
        .execute(
            "UPDATE remote_dispatches SET dispatch_fence = ?2, state = ?3, cancel_requested = 1,
               result_head_sha = NULL, updated_cursor = ?5
             WHERE dispatch_id = ?1 AND dispatch_fence = ?4",
            params![
                dispatch_id,
                advanced as i64,
                DispatchState::PendingCredentialExpiry.as_str(),
                fence as i64,
                tx.next_cursor as i64
            ],
        )
        .map_err(sql_err)?;
    let parked = DispatchRow {
        fence: advanced,
        state: DispatchState::PendingCredentialExpiry,
        ..current
    };
    Ok((
        settle_fenced(tx, &parked, operator_confirmed, now_ms)?,
        advanced,
    ))
}

pub async fn force_fence_dispatch(
    daemon: &Arc<AkortDaemon>,
    _ctx: &ConnCtx,
    request: v1::ForceFenceDispatchRequest,
) -> Result<v1::Receipt, DaemonError> {
    let (id, fence, confirmed) = (
        request.dispatch_id.clone(),
        request.dispatch_fence,
        request.operator_confirmed,
    );
    let now = daemon.mesh().clock().now_ms();
    let (state, fence) = commit(daemon, move |tx| {
        force_fence_in_tx(tx, &id, fence, confirmed, now)
    })
    .await?;
    let phase = match state {
        DispatchState::DispatchOrphanedOnOfflinePeer => v1::ReceiptPhase::Completed,
        _ => v1::ReceiptPhase::Accepted,
    };
    Ok(receipt(
        request.meta.as_ref(),
        phase,
        Some(dispatch_ref(daemon, &request.dispatch_id, fence)),
    ))
}

fn apply_cancel_ack(
    tx: &mut Tx,
    current: &DispatchRow,
    ack: &v1::CancelAck,
    now_ms: i64,
) -> Result<(), Rejection> {
    if ack.owner_epoch != current.owner_epoch || Some(ack.dispatch_fence) != proof_fence(current) {
        return Err(stale());
    }
    if !ack.exit_proven {
        return Ok(());
    }
    prove_exit(tx, current, now_ms)
}

/// The one fence whose exit proof counts: a parked row's run was fenced at exactly `fence − 1`.
fn proof_fence(current: &DispatchRow) -> Option<u64> {
    if current.state == DispatchState::PendingCredentialExpiry {
        current.fence.checked_sub(1)
    } else {
        Some(current.fence)
    }
}

/// §5 condition 2: a COMPLETED receipt naming this origin's tombstone for exactly `fence`.
fn tombstone_proof(receipt: &v1::Receipt, dispatch_id: &str, fence: u64, origin: &str) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Completed as i32)
        && receipt.result.as_ref().is_some_and(|r| {
            r.kind == "dispatch_tombstones"
                && r.id == dispatch_id
                && r.revision == fence
                && r.environment_id == origin
        })
}

/// E3 from a tombstone answered by a session whose Noise static is still the live pin, in one writer tx.
fn apply_tombstone_receipt(
    tx: &mut Tx,
    dispatch_id: &str,
    from_peer: &str,
    noise_static: &[u8; 32],
    fence: u64,
    now_ms: i64,
) -> Result<(), Rejection> {
    let current = row(tx, dispatch_id)?;
    let live_session = tx
        .sql()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM mesh_peer_pins
                            WHERE env_id = ?1 AND revoked = 0 AND noise_x25519_pub = ?2)",
            params![from_peer, noise_static.as_slice()],
            |r| r.get::<_, bool>(0),
        )
        .map_err(sql_err)?;
    if current.peer_env_id != from_peer || !live_session {
        return Err(issue(IssueCode::PermissionDenied));
    }
    if Some(fence) != proof_fence(&current) {
        return Err(stale());
    }
    prove_exit(tx, &current, now_ms)
}

/// Records E3 on an active row, then settles it per §5 (parked, reserved and claimed rows wait).
fn prove_exit(tx: &mut Tx, current: &DispatchRow, now_ms: i64) -> Result<(), Rejection> {
    let parked = current.state == DispatchState::PendingCredentialExpiry;
    if current.state.is_active() {
        tx.sql()
            .execute(
                "UPDATE remote_dispatches SET peer_exit_proven_at_ms = COALESCE(peer_exit_proven_at_ms, ?2)
                 WHERE dispatch_id = ?1",
                params![current.dispatch_id, now_ms],
            )
            .map_err(sql_err)?;
    }
    if parked {
        return settle_fenced(tx, current, false, now_ms).map(drop);
    }
    // While reserved, only the Promoter's rollback terminalizes; a claimed `completing` row settles by its return.
    if current.promotion_state == PromotionState::Reserved {
        return Ok(());
    }
    let to = match current.state {
        DispatchState::CancelRequested if current.cancel_origin.as_deref() == Some("user") => {
            DispatchState::Cancelled
        }
        DispatchState::CancelRequested => DispatchState::Failed,
        DispatchState::Dispatched | DispatchState::Running => DispatchState::Failed,
        _ => return Ok(()),
    };
    transition(tx, current, to)
}

fn apply_heartbeat(
    tx: &mut Tx,
    current: &DispatchRow,
    beat: &v1::DispatchHeartbeat,
    now_ms: i64,
) -> Result<(), Rejection> {
    if beat.owner_epoch != current.owner_epoch || beat.dispatch_fence != current.fence {
        return Err(stale());
    }
    if !current.state.is_active() {
        return Ok(());
    }
    tx.sql()
        .execute(
            "UPDATE remote_dispatches SET stale_since_ms = NULL WHERE dispatch_id = ?1",
            params![current.dispatch_id],
        )
        .map_err(sql_err)?;
    if current.state == DispatchState::Dispatched && beat.state == "running" {
        // A running lane proves the Start landed, whatever happened to its reply.
        tx.sql()
            .execute(
                "UPDATE remote_dispatches SET start_acked_at_ms = COALESCE(start_acked_at_ms, ?2)
                 WHERE dispatch_id = ?1",
                params![current.dispatch_id, now_ms],
            )
            .map_err(sql_err)?;
        transition(tx, current, DispatchState::Running)?;
    }
    Ok(())
}

/// Origin receiver for `CancelAck`/`DispatchHeartbeat`, called by DeliverPeerMessage inside the same
/// writer transaction that inserts the `peer_inbox` row, so dedupe and the state change commit together.
/// `from_env` is the authenticated envelope signer; it must equal the dispatch's peer.
pub fn apply_peer_payload(
    tx: &mut Tx,
    from_env: &str,
    payload: &v1::PeerPayload,
    now_ms: i64,
) -> Result<(), Rejection> {
    let dispatch_id = match &payload.kind {
        Some(v1::peer_payload::Kind::CancelAck(ack)) => &ack.dispatch_id,
        Some(v1::peer_payload::Kind::DispatchHeartbeat(beat)) => &beat.dispatch_id,
        Some(v1::peer_payload::Kind::OwnerChanged(_)) | None => return Ok(()),
    };
    let current = row(tx, dispatch_id)?;
    if current.peer_env_id != from_env {
        return Err(issue(IssueCode::PermissionDenied));
    }
    match &payload.kind {
        Some(v1::peer_payload::Kind::CancelAck(ack)) => apply_cancel_ack(tx, &current, ack, now_ms),
        Some(v1::peer_payload::Kind::DispatchHeartbeat(beat)) => {
            apply_heartbeat(tx, &current, beat, now_ms)
        }
        _ => Ok(()),
    }
}

/// The pinned, unrevoked ed25519 key of a linked peer.
pub async fn pinned_ed25519(daemon: &AkortDaemon, env_id: &str) -> Result<Vec<u8>, DaemonError> {
    let env = env_id.to_owned();
    daemon
        .query_ledger(move |sql| {
            Ok(sql
                .query_row(
                    "SELECT ed25519_pub FROM mesh_peer_pins WHERE env_id = ?1 AND revoked = 0",
                    params![env],
                    |r| r.get::<_, Vec<u8>>(0),
                )
                .optional()?)
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
        .ok_or_else(|| DaemonError::QuarantineRejected(format!("{env_id} is not a pinned peer")))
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

fn verify_attestation(pinned: &[u8], att: &v1::LaneReturnAttestation) -> Result<(), DaemonError> {
    let refs = artifact_refs(&att.test_artifact_refs);
    let message = canon::lane_return_attestation(&canon::LaneReturnFields {
        dispatch_id: &att.dispatch_id,
        lane_id: &att.lane_id,
        repo_id: &att.repo_id,
        owner_epoch: att.owner_epoch,
        dispatch_fence: att.dispatch_fence,
        base_sha: &att.base_sha,
        dispatched_sha: &att.dispatched_sha,
        result_head_sha: &att.result_head_sha,
        bundle_sha256: &att.bundle_sha256,
        test_artifact_refs: &refs,
    });
    canon::verify(pinned, &message, &att.sender_ed25519_sig).map_err(|_| {
        DaemonError::QuarantineRejected("return attestation signature does not verify".into())
    })
}

fn verify_no_change(pinned: &[u8], notice: &v1::NoChangeReturnManifest) -> Result<(), DaemonError> {
    let refs = artifact_refs(&notice.test_artifact_refs);
    let message = canon::no_change_return(&canon::NoChangeReturnFields {
        dispatch_id: &notice.dispatch_id,
        lane_id: &notice.lane_id,
        repo_id: &notice.repo_id,
        dispatched_sha: &notice.dispatched_sha,
        clean_tree_digest: &notice.clean_tree_digest,
        test_artifact_refs: &refs,
        owner_epoch: notice.owner_epoch,
        dispatch_fence: notice.dispatch_fence,
    });
    canon::verify(pinned, &message, &notice.sender_ed25519_sig).map_err(|_| {
        DaemonError::QuarantineRejected("no-change return signature does not verify".into())
    })
}

/// The signed claims of a return, checked against the row before any import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReturnClaim<'a> {
    pub dispatch_id: &'a str,
    pub lane_id: &'a str,
    pub repo_id: &'a str,
    pub owner_epoch: u64,
    pub dispatch_fence: u64,
    pub dispatched_sha: &'a str,
    /// The pinned key the return's signature verified under; the writer requires it still be the live pin.
    pub signer_ed25519: &'a [u8],
}

/// Why a return can never be accepted: fence and owner epoch only move forward, so neither can change later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnRefusal {
    /// The sender is not the dispatch's pinned peer.
    Foreign,
    /// The dispatch's own peer sent a stale fence or epoch, differing claims, or a dispatch that is cancelled,
    /// fenced or settled.
    Late(&'static str),
}

impl std::fmt::Display for ReturnRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Foreign => {
                f.write_str("late or foreign return: sender is not the dispatch's peer")
            }
            Self::Late(why) => write!(f, "late or foreign return: {why}"),
        }
    }
}

/// A late bundle (stale fence/epoch, cancelled, fenced or settled dispatch) or a foreign one is refused.
pub fn check_return(
    current: &DispatchRow,
    from_env: &str,
    claim: &ReturnClaim,
) -> Result<(), ReturnRefusal> {
    use ReturnRefusal::{Foreign, Late};
    if current.peer_env_id != from_env {
        return Err(Foreign);
    }
    if claim.dispatch_id != current.dispatch_id
        || claim.lane_id != current.lane_id
        || Some(claim.repo_id) != current.repo_id.as_deref()
    {
        return Err(Late("dispatch, lane or repo differ"));
    }
    if claim.owner_epoch != current.owner_epoch || claim.dispatch_fence != current.fence {
        return Err(Late("stale fence or owner epoch"));
    }
    if current.cancel_requested
        || !matches!(
            current.state,
            DispatchState::Dispatched | DispatchState::Running | DispatchState::Completing
        )
    {
        return Err(Late("dispatch is no longer running"));
    }
    if claim.dispatched_sha != current.dispatched_sha {
        return Err(Late("dispatched_sha differs from the persisted one"));
    }
    Ok(())
}

fn refusal_receipt(dispatch_id: &str, code: IssueCode) -> v1::BundleReceipt {
    v1::BundleReceipt {
        dispatch_id: dispatch_id.to_owned(),
        accepted: false,
        issue: Some(issue(code).into_issue()),
        ..Default::default()
    }
}

/// The origin's answer to a return it can never accept; it writes nothing, so a replay answers the same.
/// The dispatch's own peer gets the explicit refusal receipt it settles on; any other sender gets a bare
/// `PERMISSION_DENIED` (pending on its side), so a dispatch it does not own is neither written nor described.
pub fn refusal_answer(
    dispatch_id: &str,
    refusal: ReturnRefusal,
) -> Result<v1::BundleReceipt, Status> {
    match refusal {
        ReturnRefusal::Foreign => Err(Status::permission_denied(refusal.to_string())),
        ReturnRefusal::Late(_) => Ok(refusal_receipt(dispatch_id, IssueCode::RevisionConflict)),
    }
}

async fn load_row(daemon: &AkortDaemon, dispatch_id: &str) -> Result<DispatchRow, DaemonError> {
    let id = dispatch_id.to_owned();
    daemon
        .query_ledger(move |sql| Ok(load_dispatch(sql, &id)?))
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
        .ok_or_else(|| DaemonError::QuarantineRejected(format!("unknown dispatch {dispatch_id}")))
}

/// `hex(sha256(sender_ed25519_sig))`: the identity of one signed return (§1.3).
pub fn return_id(sender_ed25519_sig: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(sender_ed25519_sig))
}

/// What a signed return records beyond its dispatch tuple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReturnKind {
    /// The staged `origin_return` attempt holding `result_head_sha`, imported for `repo_common_dir`.
    Out {
        attempt_id: String,
        result_head_sha: String,
        repo_common_dir: String,
    },
    NoChange,
}

/// `Fresh`: this transaction recorded the decision. `Replay`: the same return already had; nothing changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Fresh,
    Replay,
}

const MAX_FAILURE_REASON: usize = 4096;

fn capped_reason(reason: &str) -> String {
    let mut end = reason.len().min(MAX_FAILURE_REASON);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].to_owned()
}

/// The same signed return replays; a different one after a decision is refused.
fn recorded(current: &DispatchRow, return_id: &str) -> Result<Option<Recorded>, Rejection> {
    match current.return_id.as_deref() {
        None => Ok(None),
        Some(claimed) if claimed == return_id => Ok(Some(Recorded::Replay)),
        Some(_) => Err(issue(IssueCode::IdempotencyConflict)),
    }
}

/// Re-proves a return under the writer: the current claim, from a sender still pinned under the exact key the
/// return verified with (a revoke and re-pair under a new key never authorizes it).
fn check_claim(
    tx: &Tx,
    current: &DispatchRow,
    from_env: &str,
    claim: &ReturnClaim,
) -> Result<(), Rejection> {
    check_return(current, from_env, claim).map_err(|_| stale())?;
    let pinned: bool = tx
        .sql()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM mesh_peer_pins
               WHERE env_id = ?1 AND revoked = 0 AND ed25519_pub = ?2)",
            params![from_env, claim.signer_ed25519],
            |r| r.get(0),
        )
        .map_err(sql_err)?;
    if pinned {
        Ok(())
    } else {
        Err(issue(IssueCode::PermissionDenied))
    }
}

/// `dispatched/running → completing` (Out: the staged attempt must carry exactly this dispatch's binding) or
/// `→ no_change` (no attempt). Sets `return_id` (E2) and, for Out, `return_attempt_id` before any promotion.
pub fn claim_return(
    tx: &mut Tx,
    from_env: &str,
    claim: &ReturnClaim,
    return_id: &str,
    kind: &ReturnKind,
) -> Result<Recorded, Rejection> {
    let current = row(tx, claim.dispatch_id)?;
    if let Some(replay) = recorded(&current, return_id)? {
        return Ok(replay);
    }
    check_claim(tx, &current, from_env, claim)?;
    let to = match kind {
        ReturnKind::Out {
            attempt_id,
            result_head_sha,
            repo_common_dir,
        } => {
            let bound: bool = tx
                .sql()
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM quarantine_attempts
                       WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = 'origin_return'
                         AND state = 'staged' AND tip_sha = ?3 AND origin_env_id = ?4 AND repo_id = ?5
                         AND owner_epoch = ?6 AND dispatch_fence = ?7 AND ref_name = ?8)",
                    params![
                        current.dispatch_id,
                        attempt_id,
                        result_head_sha,
                        tx.env,
                        claim.repo_id,
                        current.owner_epoch as i64,
                        current.fence as i64,
                        out_ref(&current.dispatch_id)
                    ],
                    |r| r.get(0),
                )
                .map_err(sql_err)?;
            if !bound {
                return Err(stale());
            }
            tx.sql()
                .execute(
                    "UPDATE remote_dispatches SET return_id = ?2, return_attempt_id = ?3,
                       result_head_sha = ?4, repo_common_dir = ?5
                     WHERE dispatch_id = ?1 AND return_id IS NULL",
                    params![
                        current.dispatch_id,
                        return_id,
                        attempt_id,
                        result_head_sha,
                        repo_common_dir
                    ],
                )
                .map_err(sql_err)?;
            DispatchState::Completing
        }
        ReturnKind::NoChange => {
            tx.sql()
                .execute(
                    "UPDATE remote_dispatches SET return_id = ?2 WHERE dispatch_id = ?1 AND return_id IS NULL",
                    params![current.dispatch_id, return_id],
                )
                .map_err(sql_err)?;
            DispatchState::NoChange
        }
    };
    transition(tx, &current, to)?;
    Ok(Recorded::Fresh)
}

/// `dispatched/running → failed` for a current, signed return whose content is refused (E2); it commits before
/// the explicit refusal receipt.
pub fn reject_return(
    tx: &mut Tx,
    from_env: &str,
    claim: &ReturnClaim,
    return_id: &str,
    reason: &str,
) -> Result<Recorded, Rejection> {
    let current = row(tx, claim.dispatch_id)?;
    if let Some(replay) = recorded(&current, return_id)? {
        return Ok(replay);
    }
    check_claim(tx, &current, from_env, claim)?;
    tx.sql()
        .execute(
            "UPDATE remote_dispatches SET return_id = ?2, failure_reason = ?3
             WHERE dispatch_id = ?1 AND return_id IS NULL",
            params![current.dispatch_id, return_id, capped_reason(reason)],
        )
        .map_err(sql_err)?;
    transition(tx, &current, DispatchState::Failed)?;
    Ok(Recorded::Fresh)
}

/// `completing → failed` on a definitive destination-closure failure (E2: the claim set `return_id`);
/// `promotion_state` stays `none`.
pub fn fail_publish(
    tx: &mut Tx,
    dispatch_id: &str,
    fence: u64,
    return_id: &str,
    reason: &str,
) -> Result<(), Rejection> {
    let failed = tx
        .sql()
        .execute(
            "UPDATE remote_dispatches SET state = 'failed', failure_reason = ?4, updated_cursor = ?5
             WHERE dispatch_id = ?1 AND dispatch_fence = ?2 AND return_id = ?3 AND state = 'completing'
               AND promotion_state = 'none' AND cancel_requested = 0",
            params![
                dispatch_id,
                fence as i64,
                return_id,
                capped_reason(reason),
                tx.next_cursor as i64
            ],
        )
        .map_err(sql_err)?;
    if failed == 1 { Ok(()) } else { Err(stale()) }
}

fn out_ref(dispatch_id: &str) -> String {
    format!("refs/akort/dispatch/{dispatch_id}/out")
}

fn pending(why: impl std::fmt::Display) -> Status {
    Status::unavailable(why.to_string())
}

/// The committed decision on `return_id`, which every replay of that return answers; `None` while undecided.
fn decision(row: &DispatchRow, return_id: &str) -> Option<v1::BundleReceipt> {
    if row.return_id.as_deref() != Some(return_id) {
        return None;
    }
    let refused = |code: IssueCode| refusal_receipt(&row.dispatch_id, code);
    match row.state {
        DispatchState::Completed | DispatchState::NoChange => Some(v1::BundleReceipt {
            dispatch_id: row.dispatch_id.clone(),
            accepted: true,
            verified_tip_sha: row.result_head_sha.clone(),
            ..Default::default()
        }),
        DispatchState::Failed => Some(refused(IssueCode::InvalidArgument)),
        DispatchState::Cancelled | DispatchState::DispatchOrphanedOnOfflinePeer => {
            Some(refused(IssueCode::RevisionConflict))
        }
        _ => None,
    }
}

/// The claimed `origin_return` attempt as lane Q staged it: tip and the packs it imported.
async fn staged_return(
    daemon: &Arc<AkortDaemon>,
    dispatch_id: &str,
    attempt_id: &str,
) -> Result<Quarantined, DaemonError> {
    let key = AttemptKey {
        dispatch_id: dispatch_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
        direction: QuarantineDirection::OriginReturn,
    };
    let (d, a) = (key.dispatch_id.clone(), key.attempt_id.clone());
    let tip = daemon
        .query_ledger(move |sql| {
            Ok(sql
                .query_row(
                    "SELECT tip_sha FROM quarantine_attempts
                     WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = 'origin_return'
                       AND state = 'staged'",
                    params![d, a],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
        .ok_or_else(|| DaemonError::Invalid(format!("attempt {attempt_id} is not staged")))?;
    let packs = AttemptLedger::packs(&**daemon, &key)
        .await?
        .unwrap_or_default();
    Ok(Quarantined {
        staging_ref: Some(key.staging_ref()),
        key,
        state: QuarantineState::Staged,
        tip_sha: Some(tip),
        packs,
    })
}

impl Dispatcher {
    /// The committed answer to `return_id`, settling its claimed Out return first; `UNAVAILABLE` until decided.
    async fn answer(
        self: &Arc<Self>,
        dispatch_id: &str,
        return_id: &str,
    ) -> Result<v1::BundleReceipt, Status> {
        let current = load_row(self.daemon(), dispatch_id)
            .await
            .map_err(pending)?;
        if current.return_id.as_deref() != Some(return_id) {
            return Err(pending("another return was claimed for this dispatch"));
        }
        if let Some(receipt) = decision(&current, return_id) {
            return Ok(receipt);
        }
        self.settle_now(dispatch_id).await;
        let settled = load_row(self.daemon(), dispatch_id)
            .await
            .map_err(pending)?;
        decision(&settled, return_id)
            .ok_or_else(|| pending("the claimed return is not settled yet"))
    }

    /// The answer to a return for a row that already claimed one: its own decision on replay, else a refusal.
    async fn answer_claimed(
        self: &Arc<Self>,
        from_env: &str,
        current: &DispatchRow,
        return_id: &str,
    ) -> Result<v1::BundleReceipt, Status> {
        if current.peer_env_id != from_env {
            return refusal_answer(&current.dispatch_id, ReturnRefusal::Foreign);
        }
        if current.return_id.as_deref() != Some(return_id) {
            let other = ReturnRefusal::Late("another return was claimed for this dispatch");
            return refusal_answer(&current.dispatch_id, other);
        }
        self.answer(&current.dispatch_id, return_id).await
    }

    /// Commits `decide` (a claim or a rejection), then answers from the committed row.
    async fn record(
        self: &Arc<Self>,
        dispatch_id: &str,
        return_id: &str,
        decide: impl FnOnce(&mut Tx) -> Result<Recorded, Rejection> + Send + 'static,
    ) -> Result<v1::BundleReceipt, Status> {
        match write(self.daemon(), decide).await {
            Ok(Ok(_)) => {
                self.committed();
                self.answer(dispatch_id, return_id).await
            }
            Ok(Err(rejection)) => Err(pending(rejected(rejection))),
            Err(error) => Err(pending(error)),
        }
    }

    async fn reject(
        self: &Arc<Self>,
        from_env: &str,
        claim: OwnedClaim,
        return_id: String,
        reason: String,
    ) -> Result<v1::BundleReceipt, Status> {
        let (id, from, key) = (
            claim.dispatch_id.clone(),
            from_env.to_owned(),
            return_id.clone(),
        );
        self.record(&id, &return_id, move |tx| {
            reject_return(tx, &from, &claim.borrow(), &key, &reason)
        })
        .await
    }
}

#[derive(Debug, Clone)]
struct OwnedClaim {
    dispatch_id: String,
    lane_id: String,
    repo_id: String,
    owner_epoch: u64,
    dispatch_fence: u64,
    dispatched_sha: String,
    signer_ed25519: Vec<u8>,
}

impl OwnedClaim {
    fn out(att: &v1::LaneReturnAttestation, signer_ed25519: Vec<u8>) -> Self {
        Self {
            dispatch_id: att.dispatch_id.clone(),
            lane_id: att.lane_id.clone(),
            repo_id: att.repo_id.clone(),
            owner_epoch: att.owner_epoch,
            dispatch_fence: att.dispatch_fence,
            dispatched_sha: att.dispatched_sha.clone(),
            signer_ed25519,
        }
    }

    fn no_change(notice: &v1::NoChangeReturnManifest, signer_ed25519: Vec<u8>) -> Self {
        Self {
            dispatch_id: notice.dispatch_id.clone(),
            lane_id: notice.lane_id.clone(),
            repo_id: notice.repo_id.clone(),
            owner_epoch: notice.owner_epoch,
            dispatch_fence: notice.dispatch_fence,
            dispatched_sha: notice.dispatched_sha.clone(),
            signer_ed25519,
        }
    }

    fn borrow(&self) -> ReturnClaim<'_> {
        ReturnClaim {
            dispatch_id: &self.dispatch_id,
            lane_id: &self.lane_id,
            repo_id: &self.repo_id,
            owner_epoch: self.owner_epoch,
            dispatch_fence: self.dispatch_fence,
            dispatched_sha: &self.dispatched_sha,
            signer_ed25519: &self.signer_ed25519,
        }
    }
}

/// Origin Out return (§2.4): signature and claim first (late returns never import), then lane Q's import,
/// `claim_return` and the settle. Only a committed decision answers `Ok`; everything else is `UNAVAILABLE`.
pub async fn accept_return(
    dispatcher: &Arc<Dispatcher>,
    from_env: &str,
    received: bundle::Received,
    attempt_dir: &Path,
) -> Result<v1::BundleReceipt, Status> {
    let daemon = dispatcher.daemon();
    let Some(v1::bundle_chunk::Metadata::ReturnAttestation(att)) = received.metadata.clone() else {
        return Err(pending("a return needs a signed attestation"));
    };
    let pinned = pinned_ed25519(daemon, from_env).await.map_err(pending)?;
    verify_attestation(&pinned, &att).map_err(pending)?;
    if att.dispatch_id != received.dispatch_id {
        return Err(pending("attestation names another dispatch"));
    }
    let rid = return_id(&att.sender_ed25519_sig);
    let current = load_row(daemon, &att.dispatch_id).await.map_err(pending)?;
    if current.return_id.is_some() {
        return dispatcher.answer_claimed(from_env, &current, &rid).await;
    }
    let claim = OwnedClaim::out(&att, pinned);
    if let Err(refusal) = check_return(&current, from_env, &claim.borrow()) {
        return refusal_answer(&current.dispatch_id, refusal);
    }
    let manifest = v1::BundleManifest {
        dispatch_id: att.dispatch_id.clone(),
        bundle_sha256: att.bundle_sha256.clone(),
        ..Default::default()
    };
    let refused = match bundle::check_digest(&received, &manifest) {
        Err(error) => Some(error.to_string()),
        Ok(()) if att.result_head_sha == att.dispatched_sha => {
            Some("an unchanged head must be a NoChange return".to_owned())
        }
        Ok(()) => None,
    };
    if let Some(reason) = refused {
        return dispatcher.reject(from_env, claim, rid, reason).await;
    }
    let host = &dispatcher.host;
    let repo = resolve_worktree(&current)
        .and_then(|worktree| repo_common_dir(&worktree))
        .map_err(pending)?;
    let repo_common = repo
        .to_str()
        .ok_or_else(|| pending("repo common dir is not UTF-8"))?
        .to_owned();
    let user_objects = repo.join("objects");
    let imp = host.layout.import_repo(&repo).map_err(pending)?;
    host.owned_repo(&imp, vec![user_objects.clone()])
        .map_err(pending)?;
    let wip_objects = host
        .layout
        .wip_dir(&att.dispatch_id)
        .map_err(pending)?
        .join("wip.git/objects");
    let attempt_id = attempt_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| pending("attempt dir has no name"))?
        .to_owned();
    let request = QuarantineRequest {
        key: AttemptKey {
            dispatch_id: att.dispatch_id.clone(),
            attempt_id,
            direction: QuarantineDirection::OriginReturn,
        },
        binding: AttemptBinding {
            origin_env_id: daemon.environment_id().to_owned(),
            repo_id: att.repo_id.clone(),
            owner_epoch: att.owner_epoch,
            dispatch_fence: att.dispatch_fence,
            ref_name: out_ref(&att.dispatch_id),
        },
        attempt_dir: attempt_dir.to_path_buf(),
        bundle: received.path.clone(),
        mirror: imp,
        mirror_alternates: vec![user_objects, wip_objects],
        advertised_ref: out_ref(&att.dispatch_id),
        expected_prerequisites: vec![att.dispatched_sha.clone()],
        expected_tip: Some(att.result_head_sha.clone()),
        ro_dir: host.layout.ro_dir(),
    };
    let staged = match host
        .quarantine()
        .import_closure(
            &request,
            std::slice::from_ref(&current.base_sha),
            &claim.signer_ed25519,
        )
        .await
    {
        Ok(staged) => staged,
        Err(DaemonError::QuarantineRejected(reason)) => {
            return dispatcher.reject(from_env, claim, rid, reason).await;
        }
        Err(error) => return Err(pending(error)),
    };
    let kind = ReturnKind::Out {
        attempt_id: staged.key.attempt_id,
        result_head_sha: att.result_head_sha.clone(),
        repo_common_dir: repo_common,
    };
    let (from, key) = (from_env.to_owned(), rid.clone());
    dispatcher
        .record(&att.dispatch_id, &rid, move |tx| {
            claim_return(tx, &from, &claim.borrow(), &key, &kind)
        })
        .await
}

/// Origin NoChange return: a signed manifest and no attempt; the claim alone decides it.
pub async fn accept_no_change(
    dispatcher: &Arc<Dispatcher>,
    from_env: &str,
    notice: v1::NoChangeReturnManifest,
) -> Result<v1::BundleReceipt, Status> {
    let daemon = dispatcher.daemon();
    let pinned = pinned_ed25519(daemon, from_env).await.map_err(pending)?;
    verify_no_change(&pinned, &notice).map_err(pending)?;
    let rid = return_id(&notice.sender_ed25519_sig);
    let current = load_row(daemon, &notice.dispatch_id)
        .await
        .map_err(pending)?;
    if current.return_id.is_some() {
        return dispatcher.answer_claimed(from_env, &current, &rid).await;
    }
    let claim = OwnedClaim::no_change(&notice, pinned);
    if let Err(refusal) = check_return(&current, from_env, &claim.borrow()) {
        return refusal_answer(&current.dispatch_id, refusal);
    }
    let (from, key) = (from_env.to_owned(), rid.clone());
    dispatcher
        .record(&notice.dispatch_id, &rid, move |tx| {
            claim_return(tx, &from, &claim.borrow(), &key, &ReturnKind::NoChange)
        })
        .await
}

/// Streams chunks into a fresh `$Q/<d>/<attempt>/rw/in.bundle` (512 MiB cap) and hands it to `accept`;
/// a failure removes the attempt dir.
pub async fn receive_into_attempt<S, F, R>(
    lanes: &DispatchHost,
    mut chunks: S,
    accept: F,
) -> Result<R, DaemonError>
where
    S: Stream<Item = Result<v1::BundleChunk, Status>> + Unpin,
    F: AsyncFnOnce(bundle::Received, PathBuf) -> Result<R, DaemonError>,
{
    let next = async |chunks: &mut S| {
        chunks
            .next()
            .await
            .ok_or_else(|| DaemonError::QuarantineRejected("bundle stream ended early".into()))?
            .map_err(|status| DaemonError::Invalid(status.message().to_owned()))
    };
    let first = next(&mut chunks).await?;
    let attempt_id = uuid::Uuid::now_v7().simple().to_string();
    let attempt_dir = lanes.layout.attempt_dir(&first.dispatch_id, &attempt_id)?;
    let rw = attempt_dir.join("rw");
    std::fs::create_dir_all(&rw)?;
    let outcome = async {
        let mut receiver =
            bundle::BundleReceiver::create(&rw.join("in.bundle"), GitLimits::MAX_BUNDLE_BYTES)
                .await?;
        let mut chunk = first;
        loop {
            if let Some(received) = receiver.push(chunk).await? {
                return accept(received, attempt_dir.clone()).await;
            }
            chunk = next(&mut chunks).await?;
        }
    }
    .await;
    if outcome.is_err() {
        super::quarantine::remove_attempt(&attempt_dir)?;
    }
    outcome
}

/// The origin's `ReturnLaneBundle` handler: only a pinned mesh peer may return a lane, and only once the origin
/// finished boot reconcile.
pub async fn return_lane_bundle_rpc(
    daemon: &Arc<AkortDaemon>,
    request: tonic::Request<tonic::Streaming<v1::BundleChunk>>,
) -> Result<v1::BundleReceipt, Status> {
    let ctx = super::conn_ctx(&request);
    let peer = bundle::mesh_sender(&ctx)?.to_owned();
    let dispatcher = dispatcher(daemon.environment_id())
        .filter(|dispatcher| dispatcher.is_ready())
        .ok_or_else(|| pending("origin lanes are not ready"))?;
    receive_return(&dispatcher, &peer, request.into_inner()).await
}

/// Origin `ReturnLaneBundle`: a NoChange return is one empty final chunk and never gets an attempt; an Out return
/// streams into a fresh attempt ([`receive_into_attempt`]), removed once [`accept_return`] answered.
pub async fn receive_return<S>(
    dispatcher: &Arc<Dispatcher>,
    from_env: &str,
    mut chunks: S,
) -> Result<v1::BundleReceipt, Status>
where
    S: Stream<Item = Result<v1::BundleChunk, Status>> + Unpin,
{
    let first = chunks
        .next()
        .await
        .ok_or_else(|| pending("return stream ended early"))??;
    if let Some(v1::bundle_chunk::Metadata::NoChangeReturn(notice)) = &first.metadata {
        if first.ordinal != 0
            || !first.data.is_empty()
            || !first.final_chunk
            || first.dispatch_id != notice.dispatch_id
        {
            return Err(pending("a NoChange return is one empty final chunk"));
        }
        return accept_no_change(dispatcher, from_env, notice.clone()).await;
    }
    let chunks = tokio_stream::once(Ok(first)).chain(chunks);
    receive_into_attempt(&dispatcher.host, chunks, async |received, attempt_dir| {
        let answer = accept_return(dispatcher, from_env, received, &attempt_dir).await;
        super::quarantine::remove_attempt(&attempt_dir)?;
        Ok(answer)
    })
    .await
    .map_err(pending)?
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::daemon::DaemonConfig;
    use crate::mesh::lane_process;
    use crate::state::MissionMeta;

    const MISSION: &str = "m1";
    const LANE: &str = "lane-a";
    const PEER: &str = "env-peer";
    const PEER_NOISE: [u8; 32] = [2; 32];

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

    struct TempRoot(PathBuf);

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct Fixture {
        root: TempRoot,
        daemon: Arc<AkortDaemon>,
        peer_key: ed25519_dalek::SigningKey,
        /// A real git worktree outside both roots, with one commit.
        repo: PathBuf,
    }

    fn open_daemon_at(
        root: &Path,
        work: &str,
        clock: Option<Arc<dyn crate::mesh::BootClock>>,
    ) -> Arc<AkortDaemon> {
        std::fs::create_dir_all(root.join(work)).expect("work root");
        let mut config = DaemonConfig::new(root.join("state")).with_mesh_work_root(root.join(work));
        if let Some(clock) = clock {
            config = config.with_mesh_clock(clock);
        }
        AkortDaemon::open(config).expect("daemon")
    }

    impl Fixture {
        async fn new() -> Self {
            Self::build(None).await
        }

        async fn build(clock: Option<Arc<dyn crate::mesh::BootClock>>) -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let root = PathBuf::from(format!("/tmp/akd-{}", &id[id.len() - 8..]));
            for dir in ["state", "data/repo", "data/ro", "data/work"] {
                std::fs::create_dir_all(root.join(dir)).expect("dir");
            }
            let repo = root.join("data/repo");
            host_git(&repo, &["init", "-q", "-b", "main"]);
            std::fs::write(repo.join("a"), "1").expect("a");
            host_git(&repo, &["add", "-A"]);
            host_git(&repo, &["commit", "-q", "-m", "base"]);
            let daemon = open_daemon_at(&root, "data/work", clock);
            let peer_key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
            let pin = crate::mesh::PeerPin {
                env_id: PEER.into(),
                ed25519_pub: peer_key.verifying_key().to_bytes(),
                noise_x25519_pub: PEER_NOISE,
                sealing_x25519_pub: [3; 32],
                revoked: false,
            };
            daemon
                .host(move |tx| {
                    let env = tx.env.to_owned();
                    tx.internal().missions.insert(
                        MISSION.into(),
                        MissionMeta {
                            owner_epoch: 1,
                            owner_environment_id: env,
                            checkpoint: None,
                            ..Default::default()
                        },
                    );
                    crate::mesh::pin_peer(tx, &pin, 0)
                })
                .await
                .expect("host")
                .expect("seed");
            Self {
                root: TempRoot(root),
                daemon,
                peer_key,
                repo: std::fs::canonicalize(repo).expect("repo"),
            }
        }

        fn reopen(self) -> Self {
            self.reopen_at("data/work")
        }

        fn reopen_at(self, work: &str) -> Self {
            let Self {
                root,
                daemon,
                peer_key,
                repo,
            } = self;
            daemon.shutdown();
            drop(daemon);
            let daemon = open_daemon_at(&root.0, work, None);
            Self {
                root,
                daemon,
                peer_key,
                repo,
            }
        }

        /// Contained git needs the exclusive delegated cgroup: only `#[ignore]`d tests call this.
        fn host(&self) -> DispatchHost {
            let launcher = lane_process::test_launcher(self.daemon.mesh(), crate::SHIM_ENTRY);
            DispatchHost::new(&self.daemon, launcher).expect("dispatch host")
        }

        fn begin_with(&self, lane: &str, worktree: &Path) -> Begin {
            Begin {
                mission_id: MISSION.into(),
                lane_id: lane.into(),
                agent_id: "agent-1".into(),
                peer_env_id: PEER.into(),
                repo_id: "repo".into(),
                trust_profile: "default".into(),
                worktree_path: worktree.to_string_lossy().into_owned(),
                include_untracked: false,
                lease_expires_at_ms: 1_000_000,
            }
        }

        async fn tx<R: Send + 'static>(
            &self,
            decide: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
        ) -> Result<R, Rejection> {
            self.daemon.host(decide).await.expect("writer")
        }

        async fn begin(&self, lane: &str) -> Result<Begun, Rejection> {
            let begin = self.begin_with(lane, &self.repo);
            self.tx(move |tx| begin_dispatch(tx, &begin)).await
        }

        async fn sql(&self, statement: &'static str, id: String) {
            self.tx(move |tx| {
                tx.sql()
                    .execute(statement, params![id])
                    .map(drop)
                    .map_err(sql_err)
            })
            .await
            .expect("sql");
        }

        async fn row(&self, id: &str) -> DispatchRow {
            load_row(&self.daemon, id).await.expect("row")
        }

        /// A credential lease the next Start registers as an outstanding dispatch credential.
        async fn issuance(&self, expires_at_ms: i64) {
            self.tx(move |tx| {
                tx.sql()
                    .execute(
                        "INSERT INTO credential_issuances (account_key, peer_env_id, owner_epoch,
                           grant_generation, token_generation, token_revision, expires_at_ms)
                         VALUES ('claude:acct', ?1, 1, 1, 1, 0, ?2)",
                        params![PEER, expires_at_ms],
                    )
                    .map(drop)
                    .map_err(sql_err)
            })
            .await
            .expect("issuance");
        }

        /// A dispatch that reached the peer: snapshot recorded and the start committed.
        async fn started(&self, lane: &str) -> Begun {
            let begun = self.begin(lane).await.expect("begin");
            let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
            self.tx(move |tx| {
                record_snapshot(tx, &id, fence, &"b".repeat(40), &"d".repeat(40))?;
                commit_start(tx, &id, fence, "a1", "refs/akort/staging/x/a1", 10).map(drop)
            })
            .await
            .expect("start");
            begun
        }
    }

    fn uncertain(result: Result<impl std::fmt::Debug, Rejection>) {
        assert_eq!(
            result.expect_err("guarded").code(),
            Some(IssueCode::OwnershipUncertain)
        );
    }

    #[test]
    fn state_machine_has_no_way_out_of_terminal_states() {
        use DispatchState::*;
        for to in DispatchState::ALL {
            for terminal in [
                Completed,
                NoChange,
                Cancelled,
                Failed,
                DispatchOrphanedOnOfflinePeer,
            ] {
                assert!(!can_transition(terminal, *to).expect("table"));
            }
        }
        assert!(can_transition(Running, PendingCredentialExpiry).expect("table"));
        assert!(!can_transition(PendingCredentialExpiry, Running).expect("table"));
        assert!(
            can_transition(PendingCredentialExpiry, DispatchOrphanedOnOfflinePeer).expect("table")
        );
        assert!(!can_transition(CancelRequested, Completed).expect("table"));
    }

    #[tokio::test]
    async fn dispatch_credentials_are_registered_by_the_start_commit() {
        let fx = Fixture::new().await;
        fx.issuance(5000).await;
        let begun = fx.started(LANE).await;
        let id = begun.dispatch_id.clone();
        let rows = fx
            .daemon
            .query_ledger(move |sql| {
                let mut stmt = sql.prepare(
                    "SELECT credential_id, kind FROM dispatch_credentials WHERE dispatch_id = ?1 ORDER BY kind",
                )?;
                Ok(stmt
                    .query_map(params![id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .await
            .expect("rows");
        assert_eq!(
            rows,
            vec![("lease:claude:acct:1:1:1".to_owned(), "lease".to_owned())]
        );
        assert_eq!(
            fx.row(&begun.dispatch_id).await.state,
            DispatchState::Dispatched
        );
    }

    #[tokio::test]
    async fn s8_guards_block_a_second_dispatch_and_force_fence_checks_only_reservations() {
        let fx = Fixture::new().await;
        fx.issuance(9000).await;
        let begun = fx.started(LANE).await;
        uncertain(fx.begin(LANE).await);
        assert!(
            fx.begin("lane-b").await.is_ok(),
            "other lanes are not blocked"
        );

        fx.sql(
            "UPDATE remote_dispatches SET promotion_state = 'reserved' WHERE dispatch_id = ?1",
            begun.dispatch_id.clone(),
        )
        .await;
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        uncertain(
            fx.tx(move |tx| force_fence_in_tx(tx, &id, fence, true, 100).map(|(state, _)| state))
                .await,
        );
        fx.sql(
            "UPDATE remote_dispatches SET promotion_state = 'none' WHERE dispatch_id = ?1",
            begun.dispatch_id.clone(),
        )
        .await;
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        let state = fx
            .tx(move |tx| force_fence_in_tx(tx, &id, fence, true, 100).map(|(state, _)| state))
            .await
            .expect("force fence");
        assert_eq!(
            state,
            DispatchState::PendingCredentialExpiry,
            "an active dispatch is still fenced"
        );
        assert_eq!(fx.row(&begun.dispatch_id).await.fence, begun.fence + 1);
        uncertain(fx.begin(LANE).await);
    }

    fn code(result: Result<Begun, Rejection>) -> Option<IssueCode> {
        result.expect_err("refused").code()
    }

    #[tokio::test]
    async fn writer_rechecks_relative_and_root_paths() {
        let fx = Fixture::new().await;
        let state_repo = fx.root.0.join("state/wt");
        let work_repo = fx.root.0.join("data/work/wt");
        for repo in [&state_repo, &work_repo] {
            std::fs::create_dir_all(repo).expect("dir");
        }
        for (path, expected) in [
            (PathBuf::from("data/repo"), IssueCode::InvalidArgument),
            (canonical(&state_repo), IssueCode::PermissionDenied),
            (canonical(&work_repo), IssueCode::PermissionDenied),
        ] {
            let begin = fx.begin_with(LANE, &path);
            let refused = fx.tx(move |tx| begin_dispatch(tx, &begin)).await;
            assert_eq!(
                code(refused),
                Some(expected),
                "writer re-check for {}",
                path.display()
            );
        }
    }

    #[tokio::test]
    async fn persisted_worktree_survives_reopen() {
        let fx = Fixture::new().await;
        let request = v1::DispatchBranchRequest {
            meta: Some(v1::CommandMeta {
                target: Some(v1::Target {
                    mission_id: Some(MISSION.into()),
                    node_id: Some(LANE.into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            peer_env_id: PEER.into(),
            repo_id: "repo".into(),
            trust_profile: "default".into(),
            worktree_path: fx.repo.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let id = fx
            .tx(move |tx| begin_dispatch(tx, &Begin::from_request(&request, 1_000_000)))
            .await
            .expect("staged")
            .dispatch_id;
        let fx = fx.reopen();
        let row = fx.row(&id).await;
        assert_eq!(row.worktree_path.as_deref(), fx.repo.to_str());
        let resolved = resolve_dispatch_worktree(&fx.daemon, &id)
            .await
            .expect("resolve");
        assert_eq!(resolved, fx.repo);
        assert_eq!(
            repo_common_dir(&resolved).expect("common"),
            fx.repo.join(".git")
        );
    }

    #[tokio::test]
    async fn force_fence_waits_for_outstanding_credentials_and_confirmation() {
        let fx = Fixture::new().await;
        fx.issuance(9000).await;
        let begun = fx.started(LANE).await;
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        let parked = fx
            .tx(move |tx| force_fence_in_tx(tx, &id, fence, true, 100).map(|(state, _)| state))
            .await
            .expect("fence");
        assert_eq!(parked, DispatchState::PendingCredentialExpiry);
        let next = begun.fence + 1;
        for (now, confirmed) in [(8_999, true), (9_000, false)] {
            let id = begun.dispatch_id.clone();
            let state = fx
                .tx(move |tx| {
                    force_fence_in_tx(tx, &id, next, confirmed, now).map(|(state, _)| state)
                })
                .await
                .expect("recheck");
            assert_eq!(
                state,
                DispatchState::PendingCredentialExpiry,
                "now={now} confirmed={confirmed}"
            );
        }
        let id = begun.dispatch_id.clone();
        let state = fx
            .tx(move |tx| force_fence_in_tx(tx, &id, next, true, 9_000).map(|(state, _)| state))
            .await
            .expect("settle");
        assert_eq!(state, DispatchState::DispatchOrphanedOnOfflinePeer);
        assert!(
            fx.begin(LANE).await.is_ok(),
            "the lane is free once orphaned"
        );
    }

    #[tokio::test]
    async fn cancel_and_cancel_ack() {
        let fx = Fixture::new().await;
        let staging = fx.begin(LANE).await.expect("begin");
        let (id, fence) = (staging.dispatch_id.clone(), staging.fence);
        let plan = fx
            .tx(move |tx| cancel_in_tx(tx, &id, fence))
            .await
            .expect("cancel staging");
        assert_eq!(plan, CancelPlan::Settled(DispatchState::Cancelled));

        let begun = fx.started(LANE).await;
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        assert_eq!(
            fx.tx(move |tx| cancel_in_tx(tx, &id, fence + 1))
                .await
                .expect_err("stale")
                .code(),
            Some(IssueCode::RevisionConflict)
        );
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        let plan = fx
            .tx(move |tx| cancel_in_tx(tx, &id, fence))
            .await
            .expect("cancel");
        assert_eq!(
            plan,
            CancelPlan::NotifyPeer {
                peer_env_id: PEER.into(),
                fence: begun.fence
            }
        );
        assert_eq!(
            fx.row(&begun.dispatch_id).await.state,
            DispatchState::CancelRequested
        );

        let ack = |proven: bool, fence: u64| v1::PeerPayload {
            kind: Some(v1::peer_payload::Kind::CancelAck(v1::CancelAck {
                dispatch_id: begun.dispatch_id.clone(),
                dispatch_fence: fence,
                exit_proven: proven,
                owner_epoch: 1,
                ..Default::default()
            })),
        };
        let unproven = ack(false, begun.fence);
        fx.tx(move |tx| apply_peer_payload(tx, PEER, &unproven, 0))
            .await
            .expect("unproven ack");
        assert_eq!(
            fx.row(&begun.dispatch_id).await.state,
            DispatchState::CancelRequested
        );
        let late = ack(true, begun.fence - 1);
        assert!(
            fx.tx(move |tx| apply_peer_payload(tx, PEER, &late, 0))
                .await
                .is_err(),
            "stale fence"
        );
        let proven = ack(true, begun.fence);
        fx.tx(move |tx| apply_peer_payload(tx, PEER, &proven, 0))
            .await
            .expect("ack");
        assert_eq!(
            fx.row(&begun.dispatch_id).await.state,
            DispatchState::Cancelled
        );
        assert!(fx.begin(LANE).await.is_ok());
    }

    #[tokio::test]
    async fn apply_peer_payload_rejects_another_sender() {
        let fx = Fixture::new().await;
        let begun = fx.started(LANE).await;
        let beat = |id: String, fence| v1::PeerPayload {
            kind: Some(v1::peer_payload::Kind::DispatchHeartbeat(
                v1::DispatchHeartbeat {
                    dispatch_id: id,
                    dispatch_fence: fence,
                    state: "running".into(),
                    owner_epoch: 1,
                    ..Default::default()
                },
            )),
        };
        let forged = beat(begun.dispatch_id.clone(), begun.fence);
        let denied = fx
            .tx(move |tx| apply_peer_payload(tx, "env-other", &forged, 0))
            .await;
        assert_eq!(
            denied.expect_err("wrong env").code(),
            Some(IssueCode::PermissionDenied)
        );
        assert_eq!(
            fx.row(&begun.dispatch_id).await.state,
            DispatchState::Dispatched
        );
        let genuine = beat(begun.dispatch_id.clone(), begun.fence);
        fx.tx(move |tx| apply_peer_payload(tx, PEER, &genuine, 0))
            .await
            .expect("heartbeat");
        assert_eq!(
            fx.row(&begun.dispatch_id).await.state,
            DispatchState::Running
        );
    }

    #[tokio::test]
    async fn pause_stays_pending_while_a_dispatch_is_active() {
        let fx = Fixture::new().await;
        let begun = fx.started(LANE).await;
        fx.tx(|tx| {
            tx.put(v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "missions".into(),
                    id: MISSION.into(),
                    revision: 1,
                    environment_id: tx.env.to_owned(),
                }),
                pause_phase: Some(v1::PausePhase::PausePending as i32),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("mission");
        let paused = fx
            .tx(|tx| Ok(crate::mission::reconcile_pause_pending(tx).len()))
            .await
            .expect("reconcile");
        assert_eq!(paused, 0, "an active dispatch keeps the pause pending");
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        fx.tx(move |tx| {
            cancel_in_tx(tx, &id, fence)?;
            let ack = v1::PeerPayload {
                kind: Some(v1::peer_payload::Kind::CancelAck(v1::CancelAck {
                    dispatch_id: id,
                    dispatch_fence: fence,
                    exit_proven: true,
                    owner_epoch: 1,
                    ..Default::default()
                })),
            };
            apply_peer_payload(tx, PEER, &ack, 0)
        })
        .await
        .expect("quiesced");
        let paused = fx
            .tx(|tx| Ok(crate::mission::reconcile_pause_pending(tx).len()))
            .await
            .expect("reconcile");
        assert_eq!(paused, 1);
    }

    fn claim(fx: &Fixture, row: &DispatchRow) -> OwnedClaim {
        OwnedClaim {
            signer_ed25519: fx.peer_key.verifying_key().to_bytes().to_vec(),
            dispatch_id: row.dispatch_id.clone(),
            lane_id: row.lane_id.clone(),
            repo_id: "repo".into(),
            owner_epoch: row.owner_epoch,
            dispatch_fence: row.fence,
            dispatched_sha: row.dispatched_sha.clone(),
        }
    }

    #[tokio::test]
    async fn late_bundles_are_rejected() {
        let fx = Fixture::new().await;
        let begun = fx.started(LANE).await;
        let current = fx.row(&begun.dispatch_id).await;
        let good = claim(&fx, &current);
        check_return(&current, PEER, &good.borrow()).expect("current return");
        let stale_fence = OwnedClaim {
            dispatch_fence: current.fence - 1,
            ..good.clone()
        };
        assert!(matches!(
            check_return(&current, PEER, &stale_fence.borrow()),
            Err(ReturnRefusal::Late(_))
        ));
        assert_eq!(
            check_return(&current, "env-other", &good.borrow()),
            Err(ReturnRefusal::Foreign)
        );
        let moved = OwnedClaim {
            dispatched_sha: "e".repeat(40),
            ..good.clone()
        };
        assert!(check_return(&current, PEER, &moved.borrow()).is_err());

        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        fx.tx(move |tx| force_fence_in_tx(tx, &id, fence, false, 100))
            .await
            .expect("fence");
        let fenced = fx.row(&begun.dispatch_id).await;
        assert!(
            check_return(&fenced, PEER, &good.borrow()).is_err(),
            "fenced dispatch refuses its old bundle"
        );
        let refenced = OwnedClaim {
            dispatch_fence: fenced.fence,
            ..good
        };
        assert!(
            check_return(&fenced, PEER, &refenced.borrow()).is_err(),
            "PendingCredentialExpiry takes no return"
        );
    }

    fn layout(fx: &Fixture) -> LaneLayout {
        LaneLayout::new(&fx.root.0.join("data/work")).expect("layout")
    }

    /// Dispatched at the user's HEAD with no WIP (`base == dispatched`), plus the empty `wip.git` store.
    async fn dispatched_at_head(fx: &Fixture, lane: &str) -> (Begun, String) {
        let head = host_git(&fx.repo, &["rev-parse", "HEAD"]);
        let begun = fx.begin(lane).await.expect("begin");
        let (id, fence, sha) = (begun.dispatch_id.clone(), begun.fence, head.clone());
        fx.tx(move |tx| {
            record_snapshot(tx, &id, fence, &sha, &sha)?;
            commit_start(tx, &id, fence, "a1", "refs/akort/staging/x/a1", 10).map(drop)
        })
        .await
        .expect("start");
        let wip = layout(fx)
            .wip_dir(&begun.dispatch_id)
            .expect("wip")
            .join("wip.git");
        std::fs::create_dir_all(&wip).expect("wip dir");
        host_git(&wip, &["init", "-q", "--bare"]);
        (begun, head)
    }

    /// The peer's work: a clone with one commit `name` on `base`, bundled as `base..<out ref>`.
    fn peer_commit(fx: &Fixture, id: &str, base: &str, name: &str) -> (String, PathBuf) {
        let peer = fx.root.0.join(format!("data/peer-{name}"));
        host_git(
            &fx.root.0,
            &[
                "clone",
                "-q",
                fx.repo.to_str().expect("utf8"),
                peer.to_str().expect("utf8"),
            ],
        );
        std::fs::write(peer.join(name), name).expect("work");
        host_git(&peer, &["add", "-A"]);
        host_git(&peer, &["commit", "-q", "-m", name]);
        let result = host_git(&peer, &["rev-parse", "HEAD"]);
        host_git(&peer, &["update-ref", &out_ref(id), &result]);
        let bundle = fx.root.0.join(format!("data/{name}.bundle"));
        host_git(
            &peer,
            &[
                "bundle",
                "create",
                "-q",
                bundle.to_str().expect("utf8"),
                &format!("{base}..{}", out_ref(id)),
            ],
        );
        (result, bundle)
    }

    fn attestation(
        fx: &Fixture,
        begun: &Begun,
        lane: &str,
        dispatched: &str,
        result: &str,
        bundle: &Path,
    ) -> v1::LaneReturnAttestation {
        let mut att = v1::LaneReturnAttestation {
            dispatch_id: begun.dispatch_id.clone(),
            lane_id: lane.into(),
            repo_id: "repo".into(),
            owner_epoch: begun.owner_epoch,
            dispatch_fence: begun.fence,
            base_sha: dispatched.into(),
            dispatched_sha: dispatched.into(),
            result_head_sha: result.into(),
            bundle_sha256: hex::encode(bundle::file_sha256(bundle).expect("digest")),
            ..Default::default()
        };
        let refs = artifact_refs(&[]);
        let message = canon::lane_return_attestation(&canon::LaneReturnFields {
            dispatch_id: &att.dispatch_id,
            lane_id: &att.lane_id,
            repo_id: &att.repo_id,
            owner_epoch: att.owner_epoch,
            dispatch_fence: att.dispatch_fence,
            base_sha: &att.base_sha,
            dispatched_sha: &att.dispatched_sha,
            result_head_sha: &att.result_head_sha,
            bundle_sha256: &att.bundle_sha256,
            test_artifact_refs: &refs,
        });
        att.sender_ed25519_sig = canon::sign(&fx.peer_key, &message).to_vec();
        att
    }

    fn no_change(
        fx: &Fixture,
        begun: &Begun,
        lane: &str,
        dispatched: &str,
    ) -> v1::NoChangeReturnManifest {
        no_change_signed_by(&fx.peer_key, begun, lane, dispatched)
    }

    fn no_change_signed_by(
        key: &ed25519_dalek::SigningKey,
        begun: &Begun,
        lane: &str,
        dispatched: &str,
    ) -> v1::NoChangeReturnManifest {
        let mut notice = v1::NoChangeReturnManifest {
            dispatch_id: begun.dispatch_id.clone(),
            lane_id: lane.into(),
            repo_id: "repo".into(),
            dispatched_sha: dispatched.into(),
            clean_tree_digest: "t".repeat(64),
            owner_epoch: begun.owner_epoch,
            dispatch_fence: begun.fence,
            ..Default::default()
        };
        let message = canon::no_change_return(&canon::NoChangeReturnFields {
            dispatch_id: &notice.dispatch_id,
            lane_id: &notice.lane_id,
            repo_id: &notice.repo_id,
            dispatched_sha: &notice.dispatched_sha,
            clean_tree_digest: &notice.clean_tree_digest,
            test_artifact_refs: &[],
            owner_epoch: notice.owner_epoch,
            dispatch_fence: notice.dispatch_fence,
        });
        notice.sender_ed25519_sig = canon::sign(key, &message).to_vec();
        notice
    }

    /// The wire form of one return: 64 KiB chunks, metadata on the first, `final_chunk` on the last.
    fn return_chunks(
        id: &str,
        bundle: Option<&Path>,
        metadata: v1::bundle_chunk::Metadata,
    ) -> Vec<v1::BundleChunk> {
        let bytes = bundle
            .map(|path| std::fs::read(path).expect("bundle"))
            .unwrap_or_default();
        let mut parts: Vec<Vec<u8>> = bytes.chunks(64 * 1024).map(<[u8]>::to_vec).collect();
        if parts.is_empty() {
            parts.push(Vec::new());
        }
        let last = parts.len() - 1;
        parts
            .into_iter()
            .enumerate()
            .map(|(ordinal, data)| v1::BundleChunk {
                dispatch_id: id.to_owned(),
                ordinal: ordinal as u64,
                data,
                final_chunk: ordinal == last,
                metadata: (ordinal == 0).then(|| metadata.clone()),
            })
            .collect()
    }

    async fn send(
        dispatcher: &Arc<Dispatcher>,
        chunks: &[v1::BundleChunk],
    ) -> Result<v1::BundleReceipt, Status> {
        let stream = tokio_stream::iter(chunks.iter().cloned().map(Ok));
        receive_return(dispatcher, PEER, stream).await
    }

    async fn scalar<T: rusqlite::types::FromSql + Send + 'static>(
        fx: &Fixture,
        query: &'static str,
        id: &str,
    ) -> T {
        let id = id.to_owned();
        fx.daemon
            .query_ledger(move |sql| Ok(sql.query_row(query, params![id], |r| r.get(0))?))
            .await
            .expect("scalar")
    }

    fn pending_code(answer: Result<v1::BundleReceipt, Status>) {
        assert_eq!(
            answer.expect_err("pending").code(),
            Code::Unavailable,
            "every non-decision answers UNAVAILABLE"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_rejected_return_answers_an_explicit_refusal_receipt_after_commit() {
        let fx = Fixture::new().await;
        let dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        let other = fx.root.0.join("data/other");
        std::fs::create_dir_all(&other).expect("other");
        host_git(&other, &["init", "-q", "-b", "main"]);
        std::fs::write(other.join("b"), "2").expect("b");
        host_git(&other, &["add", "-A"]);
        host_git(&other, &["commit", "-q", "-m", "unrelated"]);
        let unrelated = host_git(&other, &["rev-parse", "HEAD"]);
        host_git(
            &other,
            &["update-ref", &out_ref(&begun.dispatch_id), &unrelated],
        );
        let bundle = fx.root.0.join("data/unrelated.bundle");
        host_git(
            &other,
            &[
                "bundle",
                "create",
                "-q",
                bundle.to_str().expect("utf8"),
                &out_ref(&begun.dispatch_id),
            ],
        );
        let att = attestation(&fx, &begun, LANE, &head, &unrelated, &bundle);
        let rid = return_id(&att.sender_ed25519_sig);
        let chunks = return_chunks(
            &begun.dispatch_id,
            Some(&bundle),
            v1::bundle_chunk::Metadata::ReturnAttestation(att),
        );
        let refs_before = host_git(&fx.repo, &["for-each-ref"]);
        let receipt = send(&dispatcher, &chunks).await.expect("explicit refusal");
        assert!(!receipt.accepted);
        assert!(receipt.issue.is_some(), "the refusal names its issue");
        let row = fx.row(&begun.dispatch_id).await;
        assert_eq!(
            row.state,
            DispatchState::Failed,
            "committed before the receipt"
        );
        assert_eq!(row.return_id.as_deref(), Some(rid.as_str()), "E2");
        assert!(
            row.failure_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("is not an ancestor")),
            "{:?}",
            row.failure_reason
        );
        assert_eq!(row.result_head_sha, None);
        assert_eq!(
            host_git(&fx.repo, &["for-each-ref"]),
            refs_before,
            "user refs untouched"
        );
        let replay = send(&dispatcher, &chunks).await.expect("replayed decision");
        assert_eq!(replay, receipt, "a replay answers the committed refusal");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn an_identical_return_after_a_lost_response_is_accepted() {
        let fx = Fixture::new().await;
        let dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        let (result, bundle) = peer_commit(&fx, &begun.dispatch_id, &head, "c1");
        let att = attestation(&fx, &begun, LANE, &head, &result, &bundle);
        let chunks = return_chunks(
            &begun.dispatch_id,
            Some(&bundle),
            v1::bundle_chunk::Metadata::ReturnAttestation(att),
        );
        let first = send(&dispatcher, &chunks).await.expect("accepted");
        assert!(first.accepted);
        assert_eq!(first.verified_tip_sha.as_deref(), Some(result.as_str()));
        let row = fx.row(&begun.dispatch_id).await;
        assert_eq!(row.state, DispatchState::Completed);
        assert_eq!(
            host_git(
                &fx.repo,
                &["rev-parse", &format!("refs/akort/lanes/{LANE}")]
            ),
            result,
            "promoted"
        );
        let again = send(&dispatcher, &chunks).await.expect("replay");
        assert_eq!(again, first, "the lost response's replay is accepted");
        let attempts: i64 = scalar(
            &fx,
            "SELECT COUNT(*) FROM quarantine_attempts WHERE dispatch_id = ?1",
            &begun.dispatch_id,
        )
        .await;
        assert_eq!(attempts, 1, "a replay never imports again");
        let attempts_dir = layout(&fx).work_root.join("q").join(&begun.dispatch_id);
        let left = std::fs::read_dir(&attempts_dir).map_or(0, |dir| dir.count());
        assert_eq!(left, 0, "no attempt dir outlives its answer");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn concurrent_identical_returns_promote_once() {
        let fx = Fixture::new().await;
        let dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        let (result, bundle) = peer_commit(&fx, &begun.dispatch_id, &head, "c1");
        let att = attestation(&fx, &begun, LANE, &head, &result, &bundle);
        let chunks = return_chunks(
            &begun.dispatch_id,
            Some(&bundle),
            v1::bundle_chunk::Metadata::ReturnAttestation(att),
        );
        let (a, b) = tokio::join!(send(&dispatcher, &chunks), send(&dispatcher, &chunks));
        let accepted = [&a, &b]
            .into_iter()
            .filter(|answer| answer.as_ref().is_ok_and(|receipt| receipt.accepted))
            .count();
        assert!(accepted >= 1, "{a:?} {b:?}");
        for answer in [a, b] {
            if let Err(status) = answer {
                assert_eq!(status.code(), Code::Unavailable, "the loser stays pending");
            }
        }
        let published: i64 = scalar(
            &fx,
            "SELECT COUNT(*) FROM quarantine_attempts WHERE dispatch_id = ?1 AND published_at IS NOT NULL",
            &begun.dispatch_id,
        )
        .await;
        assert_eq!(
            published, 1,
            "only the claimed attempt is published and promoted"
        );
        let row = fx.row(&begun.dispatch_id).await;
        assert_eq!(row.state, DispatchState::Completed);
        assert_eq!(row.promotion_state, PromotionState::Committed);
        let promoted_attempt: Option<String> = scalar(
            &fx,
            "SELECT attempt_id FROM quarantine_attempts WHERE dispatch_id = ?1 AND published_at IS NOT NULL",
            &begun.dispatch_id,
        )
        .await;
        assert_eq!(promoted_attempt, row.return_attempt_id);
        assert!(send(&dispatcher, &chunks).await.expect("replay").accepted);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn an_aborted_return_that_owns_settlement_still_settles() {
        let fx = Fixture::new().await;
        let dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        let (result, bundle) = peer_commit(&fx, &begun.dispatch_id, &head, "c1");
        let att = attestation(&fx, &begun, LANE, &head, &result, &bundle);
        let chunks = return_chunks(
            &begun.dispatch_id,
            Some(&bundle),
            v1::bundle_chunk::Metadata::ReturnAttestation(att),
        );
        let barrier = fx
            .daemon
            .mesh()
            .failpoints()
            .barrier(crate::mesh::failpoint::Point::PromotionAfterCas);
        let first = {
            let (dispatcher, chunks) = (dispatcher.clone(), chunks.clone());
            tokio::spawn(async move { send(&dispatcher, &chunks).await })
        };
        barrier.reached().await;
        first.abort();
        assert!(first.await.expect_err("aborted").is_cancelled());
        barrier.release();
        let id = begun.dispatch_id.clone();
        until(&dispatcher, async || {
            let row = fx.row(&id).await;
            row.state == DispatchState::Completed
                && row.promotion_state == PromotionState::Committed
                && !dispatcher.busy.lock().contains(&(Job::Settle, id.clone()))
        })
        .await;
        assert!(send(&dispatcher, &chunks).await.expect("replay").accepted);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_re_pair_under_a_new_key_during_quarantine_never_authorizes_the_return() {
        let fx = Fixture::new().await;
        let dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        let (result, bundle) = peer_commit(&fx, &begun.dispatch_id, &head, "c1");
        let att = attestation(&fx, &begun, LANE, &head, &result, &bundle);
        let chunks = return_chunks(
            &begun.dispatch_id,
            Some(&bundle),
            v1::bundle_chunk::Metadata::ReturnAttestation(att),
        );
        let barrier = fx
            .daemon
            .mesh()
            .failpoints()
            .barrier(crate::mesh::failpoint::Point::QuarantineAfterImport);
        let first = {
            let (dispatcher, chunks) = (dispatcher.clone(), chunks.clone());
            tokio::spawn(async move { send(&dispatcher, &chunks).await })
        };
        barrier.reached().await;
        let key_b = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        exec(
            &fx,
            format!("UPDATE mesh_peer_pins SET revoked = 1 WHERE env_id = '{PEER}'"),
        )
        .await;
        exec(
            &fx,
            format!(
                "UPDATE mesh_peer_pins SET revoked = 0, ed25519_pub = x'{}' WHERE env_id = '{PEER}'",
                hex::encode(key_b.verifying_key().to_bytes())
            ),
        )
        .await;
        barrier.release();
        pending_code(first.await.expect("join"));
        let row = fx.row(&begun.dispatch_id).await;
        assert_eq!(
            (row.state, row.return_id),
            (DispatchState::Dispatched, None),
            "verified under key A, claimed under B's pin"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn an_infrastructure_error_during_accept_answers_unavailable() {
        let fx = Fixture::new().await;
        let dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        let (result, bundle) = peer_commit(&fx, &begun.dispatch_id, &head, "c1");
        let att = attestation(&fx, &begun, LANE, &head, &result, &bundle);
        let chunks = return_chunks(
            &begun.dispatch_id,
            Some(&bundle),
            v1::bundle_chunk::Metadata::ReturnAttestation(att),
        );
        let moved = fx.root.0.join("data/repo-away");
        std::fs::rename(&fx.repo, &moved).expect("hide the worktree");
        pending_code(send(&dispatcher, &chunks).await);
        let row = fx.row(&begun.dispatch_id).await;
        assert_eq!(row.state, DispatchState::Dispatched, "nothing decided");
        assert_eq!(row.return_id, None);
        std::fs::rename(&moved, &fx.repo).expect("restore");
        assert!(send(&dispatcher, &chunks).await.expect("retry").accepted);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_definitive_closure_failure_fails_the_dispatch_and_refuses_explicitly() {
        let fx = Fixture::new().await;
        let dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        let (result, bundle) = peer_commit(&fx, &begun.dispatch_id, &head, "c1");
        let att = attestation(&fx, &begun, LANE, &head, &result, &bundle);
        let chunks = return_chunks(
            &begun.dispatch_id,
            Some(&bundle),
            v1::bundle_chunk::Metadata::ReturnAttestation(att),
        );
        let id = begun.dispatch_id.clone();
        dispatcher
            .claim(Job::Settle, &id, dispatcher.now())
            .expect("hold the settle");
        pending_code(send(&dispatcher, &chunks).await);
        assert_eq!(
            fx.row(&id).await.state,
            DispatchState::Completing,
            "claimed, not settled"
        );
        let blob = host_git(&fx.repo, &["rev-parse", "HEAD:a"]);
        std::fs::remove_file(
            fx.repo
                .join(".git/objects")
                .join(&blob[..2])
                .join(&blob[2..]),
        )
        .expect("drop a destination object");
        dispatcher.release(Job::Settle, &id, None);
        let receipt = send(&dispatcher, &chunks).await.expect("explicit refusal");
        assert!(!receipt.accepted);
        let row = fx.row(&id).await;
        assert_eq!(row.state, DispatchState::Failed);
        assert_eq!(row.promotion_state, PromotionState::None);
        let reason = row.failure_reason.expect("reason");
        assert!(reason.starts_with("destination_closure:"), "{reason}");
        assert!(reason.contains(&blob) && reason.len() <= 4096, "{reason}");
        assert!(
            host_git(&fx.repo, &["for-each-ref", "refs/akort/lanes"]).is_empty(),
            "never promoted"
        );
        let published: i64 = scalar(
            &fx,
            "SELECT COUNT(*) FROM quarantine_attempts WHERE dispatch_id = ?1 AND published_at IS NOT NULL",
            &id,
        )
        .await;
        assert_eq!(
            published, 0,
            "an unverified closure is never marked published"
        );
        assert!(fx.begin(LANE).await.is_ok(), "E2 released S8");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_signed_no_change_return_claims_without_an_attempt() {
        let fx = Fixture::new().await;
        let dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        let notice = no_change(&fx, &begun, LANE, &head);
        let rid = return_id(&notice.sender_ed25519_sig);
        let chunks = return_chunks(
            &begun.dispatch_id,
            None,
            v1::bundle_chunk::Metadata::NoChangeReturn(notice),
        );
        let receipt = send(&dispatcher, &chunks).await.expect("claimed");
        assert!(receipt.accepted);
        let row = fx.row(&begun.dispatch_id).await;
        assert_eq!(row.state, DispatchState::NoChange);
        assert_eq!(row.return_id.as_deref(), Some(rid.as_str()));
        assert_eq!(row.return_attempt_id, None);
        let attempts: i64 = scalar(
            &fx,
            "SELECT COUNT(*) FROM quarantine_attempts WHERE dispatch_id = ?1",
            &begun.dispatch_id,
        )
        .await;
        assert_eq!(attempts, 0);
        assert!(
            !layout(&fx)
                .work_root
                .join("q")
                .join(&begun.dispatch_id)
                .exists(),
            "a NoChange return never gets an attempt dir"
        );
        assert_eq!(send(&dispatcher, &chunks).await.expect("replay"), receipt);
        assert!(fx.begin(LANE).await.is_ok(), "E2 released S8");
    }

    fn late_receipt(id: &str) -> v1::BundleReceipt {
        refusal_receipt(id, IssueCode::RevisionConflict)
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_late_return_is_refused_definitively_without_moving_the_origin() {
        let fx = Fixture::new().await;
        let dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        let (result, bundle) = peer_commit(&fx, &begun.dispatch_id, &head, "c1");
        let out = return_chunks(
            &begun.dispatch_id,
            Some(&bundle),
            v1::bundle_chunk::Metadata::ReturnAttestation(attestation(
                &fx, &begun, LANE, &head, &result, &bundle,
            )),
        );
        let unchanged = return_chunks(
            &begun.dispatch_id,
            None,
            v1::bundle_chunk::Metadata::NoChangeReturn(no_change(&fx, &begun, LANE, &head)),
        );
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        fx.tx(move |tx| force_fence_in_tx(tx, &id, fence, false, 100))
            .await
            .expect("fence");
        assert_eq!(
            fx.row(&begun.dispatch_id).await.state,
            DispatchState::PendingCredentialExpiry
        );
        let before = dump_rows(&fx).await;
        for chunks in [&out, &unchanged] {
            let receipt = send(&dispatcher, chunks).await.expect("definitive refusal");
            assert_eq!(receipt, late_receipt(&begun.dispatch_id));
            assert_eq!(
                send(&dispatcher, chunks).await.expect("replay"),
                receipt,
                "a replay answers the same"
            );
        }
        assert_eq!(dump_rows(&fx).await, before, "a late return writes nothing");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_second_return_after_a_claim_is_refused_without_a_write() {
        let fx = Fixture::new().await;
        let dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        let first = return_chunks(
            &begun.dispatch_id,
            None,
            v1::bundle_chunk::Metadata::NoChangeReturn(no_change(&fx, &begun, LANE, &head)),
        );
        assert!(send(&dispatcher, &first).await.expect("claimed").accepted);
        let (result, bundle) = peer_commit(&fx, &begun.dispatch_id, &head, "c1");
        let second = return_chunks(
            &begun.dispatch_id,
            Some(&bundle),
            v1::bundle_chunk::Metadata::ReturnAttestation(attestation(
                &fx, &begun, LANE, &head, &result, &bundle,
            )),
        );
        let before = dump_rows(&fx).await;
        let receipt = send(&dispatcher, &second)
            .await
            .expect("definitive refusal");
        assert_eq!(receipt, late_receipt(&begun.dispatch_id));
        assert_eq!(dump_rows(&fx).await, before);
        assert!(
            send(&dispatcher, &first).await.expect("replay").accepted,
            "the claimed return still replays its own decision"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_foreign_sender_gets_a_bare_denial_and_no_write() {
        let fx = Fixture::new().await;
        let dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        let other_key = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let pin = crate::mesh::PeerPin {
            env_id: "env-other".into(),
            ed25519_pub: other_key.verifying_key().to_bytes(),
            noise_x25519_pub: [4; 32],
            sealing_x25519_pub: [5; 32],
            revoked: false,
        };
        fx.daemon
            .host(move |tx| crate::mesh::pin_peer(tx, &pin, 0))
            .await
            .expect("host")
            .expect("pin");
        let notice = no_change_signed_by(&other_key, &begun, LANE, &head);
        let chunks = return_chunks(
            &begun.dispatch_id,
            None,
            v1::bundle_chunk::Metadata::NoChangeReturn(notice),
        );
        let before = dump_rows(&fx).await;
        let stream = tokio_stream::iter(chunks.iter().cloned().map(Ok));
        let denied = receive_return(&dispatcher, "env-other", stream)
            .await
            .expect_err("a bare denial");
        assert_eq!(denied.code(), Code::PermissionDenied);
        assert_eq!(dump_rows(&fx).await, before);
    }

    async fn exec(fx: &Fixture, statement: String) {
        fx.tx(move |tx| tx.sql().execute_batch(&statement).map_err(sql_err))
            .await
            .expect("sql");
    }

    async fn meta_of(fx: &Fixture, key: &'static str) -> Option<String> {
        fx.daemon
            .query_ledger(move |sql| Ok(meta(sql, key)?))
            .await
            .expect("meta")
    }

    /// Every row of the mesh tables, rendered value by value, to prove nothing was rewritten.
    async fn dump_rows(fx: &Fixture) -> Vec<String> {
        fx.daemon
            .query_ledger(|sql| {
                let mut out = Vec::new();
                for table in [
                    "remote_dispatches",
                    "dispatch_worktrees",
                    "remote_commands",
                    "quarantine_attempts",
                ] {
                    let mut stmt = sql.prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))?;
                    let width = stmt.column_count();
                    let mut rows = stmt.query([])?;
                    while let Some(row) = rows.next()? {
                        let values = (0..width)
                            .map(|i| row.get_ref(i).map(|v| format!("{v:?}")))
                            .collect::<Result<Vec<_>, _>>()?;
                        out.push(format!("{table}: {}", values.join("|")));
                    }
                }
                Ok(out)
            })
            .await
            .expect("dump")
    }

    /// A `cgroup_runs` root recorded on another boot, so check 4 (unknowable prior root) is satisfied.
    async fn known_prior_boot(fx: &Fixture) {
        exec(
            fx,
            "INSERT INTO mesh_roots_seen (kind, path, boot_id, first_seen_ms, last_seen_ms)
             VALUES ('cgroup_runs', '/sys/fs/cgroup/akd-retired-by-reboot', 'another-boot', 0, 0)"
                .into(),
        )
        .await;
    }

    async fn legacy_dispatch(fx: &Fixture, set: &str) -> String {
        let begun = fx.begin(LANE).await.expect("begin");
        exec(
            fx,
            format!(
                "UPDATE remote_dispatches SET {set} WHERE dispatch_id = '{}'",
                begun.dispatch_id
            ),
        )
        .await;
        begun.dispatch_id
    }

    fn refusal(result: Result<(), MeshBootError>) -> CutoverRefusal {
        match result {
            Err(MeshBootError::Cutover(refusal)) => refusal,
            other => panic!("expected a cutover refusal, got {other:?}"),
        }
    }

    fn db_only(refusal: &CutoverRefusal, names: &[String]) {
        assert_eq!(refusal.db_blockers, names);
        assert!(refusal.fs_blockers.is_empty(), "{refusal:?}");
        assert!(refusal.unreachable_roots.is_empty(), "{refusal:?}");
        assert!(!refusal.reboot_required, "{refusal:?}");
        assert_eq!(refusal.total, names.len());
    }

    fn legacy_claim(work_root: &Path) -> PathBuf {
        let pool = work_root.join("pools/repo/default");
        std::fs::create_dir_all(&pool).expect("pool");
        let claim = pool.join("pool-0.owner");
        std::fs::write(&claim, "legacy").expect("claim");
        claim
    }

    #[tokio::test]
    async fn cutover_refuses_a_legacy_completing_reserved_row() {
        let fx = Fixture::new().await;
        known_prior_boot(&fx).await;
        let id = legacy_dispatch(
            &fx,
            "state = 'completing', promotion_state = 'reserved', result_head_sha = 'c'",
        )
        .await;
        let before = dump_rows(&fx).await;
        let refused = refusal(mesh_cutover(&fx.daemon).await);
        db_only(&refused, &[format!("remote_dispatches {id} (completing)")]);
        assert_eq!(dump_rows(&fx).await, before, "the legacy row is untouched");
        assert_eq!(meta_of(&fx, META_CUTOVER).await, None);
    }

    #[tokio::test]
    async fn cutover_refuses_a_legacy_interrupted_start() {
        let fx = Fixture::new().await;
        known_prior_boot(&fx).await;
        let id = legacy_dispatch(&fx, "state = 'dispatched'").await;
        let refused = refusal(mesh_cutover(&fx.daemon).await);
        db_only(&refused, &[format!("remote_dispatches {id} (dispatched)")]);
        assert_eq!(meta_of(&fx, META_CUTOVER).await, None);
    }

    #[tokio::test]
    async fn cutover_refuses_legacy_peer_lanes_and_commands() {
        let fx = Fixture::new().await;
        known_prior_boot(&fx).await;
        exec(
            &fx,
            "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id, origin_env_id,
               lease_expires_at, state, last_contact_ms)
             VALUES ('lane-d', 'repo', 'default', 'slot-0', 'env-o', 0, 'running', 0);
             INSERT INTO remote_commands (command_id, mission_id, lane_id, peer_env_id, owner_epoch,
               dispatch_fence, lease_id, lease_fence, state, updated_cursor)
             VALUES ('cmd-run', 'm', 'l', 'env-o', 1, 1, 'lease', 1, 'running', 0),
                    ('cmd-unproven', 'm', 'l', 'env-o', 1, 1, 'lease', 1, 'exited', 0);
             UPDATE remote_commands SET sandbox_cgroup_path = '/x' WHERE command_id = 'cmd-unproven';"
                .into(),
        )
        .await;
        let refused = refusal(mesh_cutover(&fx.daemon).await);
        db_only(
            &refused,
            &[
                "dispatch_worktrees lane-d (running)".into(),
                "remote_commands cmd-run (running)".into(),
                "remote_commands cmd-unproven (exited)".into(),
            ],
        );
    }

    #[tokio::test]
    async fn cutover_refuses_a_legacy_claim_as_the_only_offender() {
        let fx = Fixture::new().await;
        let claim = legacy_claim(&fx.root.0.join("data/work"));
        let refused = refusal(mesh_cutover(&fx.daemon).await);
        assert_eq!(
            refused,
            CutoverRefusal {
                fs_blockers: vec![claim.to_string_lossy().into_owned()],
                total: 1,
                ..Default::default()
            }
        );
        assert!(dump_rows(&fx).await.is_empty(), "no rows");
        assert_eq!(meta_of(&fx, META_CUTOVER).await, None);
    }

    #[tokio::test]
    async fn cutover_inspects_a_previous_work_root() {
        let fx = Fixture::new().await;
        let claim = legacy_claim(&fx.root.0.join("data/work"));
        let fx = fx.reopen_at("data/work-b");
        let refused = refusal(mesh_cutover(&fx.daemon).await);
        assert_eq!(
            refused.fs_blockers,
            vec![claim.to_string_lossy().into_owned()],
            "root A's claim is found although the daemon now runs on root B"
        );
        assert_eq!(refused.total, 1);
    }

    #[tokio::test]
    async fn cutover_refuses_an_unreachable_recorded_root() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new().await;
        let locked = fx.root.0.join("data/locked");
        let root = locked.join("w");
        std::fs::create_dir_all(&root).expect("root");
        exec(
            &fx,
            format!(
                "INSERT INTO mesh_roots_seen (kind, path, boot_id, first_seen_ms, last_seen_ms)
                 VALUES ('work_root', '{}', '', 0, 0)",
                root.display()
            ),
        )
        .await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let result = mesh_cutover(&fx.daemon).await;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let refused = refusal(result);
        assert_eq!(
            refused.unreachable_roots,
            vec![root.to_string_lossy().into_owned()]
        );
        assert_eq!(refused.total, 1);
        assert_eq!(meta_of(&fx, META_CUTOVER).await, None);
    }

    #[tokio::test]
    async fn cutover_requires_a_reboot_when_the_prior_cgroup_root_is_unknowable() {
        let clock = Arc::new(crate::mesh::clock::FakeBootClock::new(5_000));
        let fx = Fixture::build(Some(clock.clone())).await;
        legacy_dispatch(&fx, "state = 'cancelled'").await;
        let refused = refusal(mesh_cutover(&fx.daemon).await);
        assert_eq!(
            refused,
            CutoverRefusal {
                reboot_required: true,
                total: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            meta_of(&fx, META_CUTOVER_PENDING_BOOT).await.as_deref(),
            Some("fake-boot-0")
        );
        refusal(mesh_cutover(&fx.daemon).await);

        clock.reboot("fake-boot-1");
        mesh_cutover(&fx.daemon)
            .await
            .expect("a reboot retires every earlier cgroup");
        assert_eq!(meta_of(&fx, META_CUTOVER).await.as_deref(), Some("5000"));
        assert_eq!(meta_of(&fx, META_CUTOVER_PENDING_BOOT).await, None);
    }

    #[tokio::test]
    async fn an_unreadable_boot_id_is_never_reboot_proof() {
        let clock = Arc::new(crate::mesh::clock::FakeBootClock::new(5_000));
        let fx = Fixture::build(Some(clock.clone())).await;
        legacy_dispatch(&fx, "state = 'cancelled'").await;
        refusal(mesh_cutover(&fx.daemon).await);
        known_prior_boot(&fx).await;
        clock.reboot("");
        let refused = refusal(mesh_cutover(&fx.daemon).await);
        assert!(
            refused.reboot_required,
            "neither the pending boot nor a recorded root proves a reboot from an empty read: {refused:?}"
        );
        assert_eq!(meta_of(&fx, META_CUTOVER).await, None);
    }

    #[tokio::test]
    async fn a_quiescent_legacy_db_cuts_over_once() {
        let fx = Fixture::new().await;
        known_prior_boot(&fx).await;
        let id = legacy_dispatch(&fx, "state = 'failed'").await;
        mesh_cutover(&fx.daemon).await.expect("terminal rows only");
        let stamp = meta_of(&fx, META_CUTOVER).await.expect("stamped");
        exec(
            &fx,
            format!("UPDATE remote_dispatches SET state = 'completing' WHERE dispatch_id = '{id}'"),
        )
        .await;
        legacy_claim(&fx.root.0.join("data/work"));
        mesh_cutover(&fx.daemon)
            .await
            .expect("a stamped DB is never re-checked");
        assert_eq!(meta_of(&fx, META_CUTOVER).await, Some(stamp));
    }

    #[test]
    fn refusal_display_names_distinct_actions_per_class() {
        let refusal = CutoverRefusal {
            db_blockers: vec!["remote_dispatches d1 (completing)".into()],
            fs_blockers: vec!["/w/pools/r/p/pool-0.owner".into()],
            unreachable_roots: vec!["/mnt/gone".into()],
            reboot_required: true,
            total: 4,
        };
        let text = refusal.to_string();
        let actions = [
            "finish or clear them on the previous build",
            "wipe that work root, or end those processes",
            "remount them, or recreate each as an empty directory",
            "reboot the host once",
        ];
        for action in actions {
            assert_eq!(text.matches(action).count(), 1, "{action}: {text}");
        }
        for name in ["d1", "pool-0.owner", "/mnt/gone"] {
            assert!(text.contains(name), "{name}: {text}");
        }
        let db_only = CutoverRefusal {
            db_blockers: vec!["x".into()],
            total: 1,
            ..Default::default()
        }
        .to_string();
        assert!(actions[1..].iter().all(|action| !db_only.contains(action)));
    }

    /// A process parked in a fresh cgroup at `path`; killed and removed on drop.
    struct LiveCgroup {
        path: PathBuf,
        child: std::process::Child,
    }

    impl LiveCgroup {
        fn spawn(path: PathBuf) -> Self {
            std::fs::create_dir_all(&path).expect("cgroup");
            let child = Command::new("sleep").arg("600").spawn().expect("sleep");
            std::fs::write(path.join("cgroup.procs"), child.id().to_string()).expect("join");
            Self { path, child }
        }

        fn alive(&self) -> bool {
            std::fs::read_to_string(self.path.join("cgroup.procs"))
                .is_ok_and(|procs| procs.contains(&self.child.id().to_string()))
        }
    }

    impl Drop for LiveCgroup {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir(&self.path);
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
    async fn cutover_refuses_a_populated_unprefixed_cgroup_as_the_only_offender() {
        let runs = CgroupRoot::ensure().expect("delegation").runs.clone();
        let fx = Fixture::new().await;
        record_runs_root(&fx.daemon).await.expect("runs root");
        let id = uuid::Uuid::now_v7().simple().to_string();
        let live = LiveCgroup::spawn(runs.join(format!("run-git-{id}")));
        let leftover = runs.join(format!("run-git-{id}x"));
        std::fs::create_dir(&leftover).expect("leftover");
        let refused = refusal(mesh_cutover(&fx.daemon).await);
        assert_eq!(
            refused,
            CutoverRefusal {
                fs_blockers: vec![live.path.to_string_lossy().into_owned()],
                total: 1,
                ..Default::default()
            }
        );
        assert!(live.alive(), "the live run is left running");
        assert!(!leftover.exists(), "the proven-empty sibling is removed");
        assert_eq!(meta_of(&fx, META_CUTOVER).await, None);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
    async fn cutover_inspects_a_previous_cgroup_runs_root_on_the_same_boot() {
        let root = CgroupRoot::ensure().expect("delegation").root.clone();
        let fx = Fixture::new().await;
        record_runs_root(&fx.daemon).await.expect("runs root");
        let id = uuid::Uuid::now_v7().simple().to_string();
        let r1 = root.join(format!("akd-r1-{id}"));
        let live = LiveCgroup::spawn(r1.join(format!("run-git-{id}")));
        let boot_id = fx.daemon.mesh().clock().boot_id();
        exec(
            &fx,
            format!(
                "INSERT INTO mesh_roots_seen (kind, path, boot_id, first_seen_ms, last_seen_ms)
                 VALUES ('cgroup_runs', '{}', '{boot_id}', 0, 0)",
                r1.display()
            ),
        )
        .await;
        let refused = refusal(mesh_cutover(&fx.daemon).await);
        assert_eq!(
            refused.fs_blockers,
            vec![live.path.to_string_lossy().into_owned()]
        );
        assert_eq!(refused.total, 1);

        exec(
            &fx,
            format!(
                "UPDATE mesh_roots_seen SET boot_id = 'an-earlier-boot' WHERE path = '{}'",
                r1.display()
            ),
        )
        .await;
        mesh_cutover(&fx.daemon)
            .await
            .expect("a root from another boot is retired");
        assert!(meta_of(&fx, META_CUTOVER).await.is_some());
        drop(live);
        let _ = std::fs::remove_dir(&r1);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
    async fn boot_mesh_lanes_runs_cutover_before_any_reconcile() {
        CgroupRoot::ensure().expect("delegation");
        let fx = Fixture::new().await;
        legacy_dispatch(
            &fx,
            "state = 'completing', promotion_state = 'reserved', result_head_sha = 'c'",
        )
        .await;
        exec(
            &fx,
            "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id, origin_env_id,
               lease_expires_at, state, last_contact_ms)
             VALUES ('lane-d', 'repo', 'default', 'slot-0', 'env-o', 0, 'running', 0)"
                .into(),
        )
        .await;
        let before = dump_rows(&fx).await;
        let error = boot_mesh_lanes(&fx.daemon, MeshLanesConfig::production())
            .await
            .err()
            .expect("refused");
        let MeshBootError::Cutover(refused) = error else {
            panic!("expected a cutover refusal, got {error:?}");
        };
        assert_eq!(refused.db_blockers.len(), 2, "{refused:?}");
        assert_eq!(dump_rows(&fx).await, before, "no reconciler ran");
        assert!(!crate::mesh::peer_lane::lanes_ready(&fx.daemon));
        assert!(!origin_ready(fx.daemon.environment_id()));
        assert_eq!(meta_of(&fx, META_CUTOVER).await, None);
    }

    #[derive(Debug, Default, Clone, Copy)]
    struct Calls {
        negotiate: usize,
        start: usize,
        cancel: usize,
        renew: usize,
    }

    /// An `OriginLink` that answers locally; Start and Renew replies park until the test releases them.
    struct StubLink {
        calls: tokio::sync::watch::Sender<Calls>,
        hold_start: bool,
        hold_renew: bool,
        refuse_renew: AtomicBool,
        start_gate: Semaphore,
        renew_gate: Semaphore,
        cancel_reply: parking_lot::Mutex<v1::Receipt>,
    }

    impl StubLink {
        fn new(hold_start: bool, hold_renew: bool) -> Arc<Self> {
            Arc::new(Self {
                calls: tokio::sync::watch::channel(Calls::default()).0,
                hold_start,
                hold_renew,
                refuse_renew: AtomicBool::new(false),
                start_gate: Semaphore::new(0),
                renew_gate: Semaphore::new(0),
                cancel_reply: parking_lot::Mutex::new(v1::Receipt::default()),
            })
        }

        async fn seen(&self, done: impl Fn(&Calls) -> bool) {
            let mut calls = self.calls.subscribe();
            tokio::time::timeout(Duration::from_secs(60), calls.wait_for(|c| done(c)))
                .await
                .expect("link call in time")
                .expect("link alive");
        }
    }

    impl OriginLink for StubLink {
        fn negotiate<'a>(
            &'a self,
            _: &'a Arc<AkortDaemon>,
            _: &'a str,
            _: v1::NegotiateBundleRefsRequest,
        ) -> Io<'a, Result<v1::NegotiateBundleRefsResponse, Status>> {
            self.calls.send_modify(|c| c.negotiate += 1);
            Box::pin(async { Err(Status::unavailable("stub peer offline")) })
        }

        fn stream_bundle<'a>(
            &'a self,
            _: &'a Arc<AkortDaemon>,
            _: &'a str,
            _: BundleChunkStream,
        ) -> Io<'a, Result<v1::BundleReceipt, Status>> {
            Box::pin(async { Err(Status::unavailable("stub peer offline")) })
        }

        fn start<'a>(
            &'a self,
            _: &'a Arc<AkortDaemon>,
            _: &'a str,
            _: v1::StartRemoteLaneRequest,
        ) -> Io<'a, Result<v1::Receipt, Status>> {
            self.calls.send_modify(|c| c.start += 1);
            Box::pin(async move {
                if self.hold_start {
                    self.start_gate.acquire().await.expect("gate").forget();
                }
                Ok(v1::Receipt::default())
            })
        }

        fn cancel<'a>(
            &'a self,
            _: &'a Arc<AkortDaemon>,
            _: &'a str,
            _: v1::CancelDispatchRequest,
        ) -> Io<'a, Result<(v1::Receipt, [u8; 32]), Status>> {
            let reply = self.cancel_reply.lock().clone();
            self.calls.send_modify(|c| c.cancel += 1);
            Box::pin(async move { Ok((reply, PEER_NOISE)) })
        }

        fn renew<'a>(
            &'a self,
            _: &'a Arc<AkortDaemon>,
            _: &'a str,
            _: v1::RenewDispatchLeaseRequest,
        ) -> Io<'a, Result<v1::Receipt, Status>> {
            self.calls.send_modify(|c| c.renew += 1);
            Box::pin(async move {
                if self.refuse_renew.load(Ordering::Acquire) {
                    return Err(Status::failed_precondition("return upload committed"));
                }
                if self.hold_renew {
                    self.renew_gate.acquire().await.expect("gate").forget();
                }
                Ok(v1::Receipt::default())
            })
        }
    }

    /// Installed and reconciled (ready) but with no worker running yet.
    async fn ready(fx: &Fixture, link: Arc<StubLink>, lease: Duration) -> Arc<Dispatcher> {
        let config = DispatcherConfig {
            edit_fence: Arc::new(S8EditFence),
            host: Some(fx.host()),
            lease,
            link,
        };
        let dispatcher = install(&fx.daemon, config).expect("install");
        boot_reconcile(&fx.daemon).await.expect("ready");
        dispatcher
    }

    /// Waits on dispatcher progress until `check` holds.
    async fn until(dispatcher: &Dispatcher, mut check: impl AsyncFnMut() -> bool) {
        let mut progress = dispatcher.progress();
        tokio::time::timeout(Duration::from_secs(60), async {
            while !check().await {
                progress.changed().await.expect("dispatcher alive");
            }
        })
        .await
        .expect("dispatcher progress in time");
    }

    /// `(state, start_acked_at_ms, cancel_origin, lease_expires_at, peer_exit_proven_at_ms)`.
    async fn status(
        fx: &Fixture,
        id: &str,
    ) -> (String, Option<i64>, Option<String>, i64, Option<i64>) {
        let id = id.to_owned();
        fx.daemon
            .query_ledger(move |sql| {
                Ok(sql.query_row(
                    "SELECT state, start_acked_at_ms, cancel_origin, lease_expires_at,
                            peer_exit_proven_at_ms
                     FROM remote_dispatches WHERE dispatch_id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )?)
            })
            .await
            .expect("status")
    }

    fn branch_request(worktree: &Path, include_untracked: bool) -> v1::DispatchBranchRequest {
        v1::DispatchBranchRequest {
            meta: Some(v1::CommandMeta {
                target: Some(v1::Target {
                    mission_id: Some(MISSION.into()),
                    node_id: Some(LANE.into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            peer_env_id: PEER.into(),
            repo_id: "repo".into(),
            trust_profile: "default".into(),
            worktree_path: worktree.to_string_lossy().into_owned(),
            include_untracked,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn ledger_route_refuses_a_non_worktree_and_a_non_canonical_path() {
        let fx = Fixture::new().await;
        let plain = fx.root.0.join("data/plain");
        let sub = fx.repo.join("sub");
        let link = fx.root.0.join("data/link");
        std::fs::create_dir_all(&plain).expect("plain");
        std::fs::create_dir_all(&sub).expect("sub");
        std::os::unix::fs::symlink(&fx.repo, &link).expect("symlink");
        for path in [plain, sub.clone(), sub.join(".."), link] {
            let begin = fx.begin_with(LANE, &path);
            let refused = fx.tx(move |tx| begin_dispatch(tx, &begin)).await;
            assert_eq!(
                code(refused),
                Some(IssueCode::InvalidArgument),
                "{}",
                path.display()
            );
        }
        assert!(
            fx.begin(LANE).await.is_ok(),
            "the canonical toplevel stages"
        );
    }

    #[tokio::test]
    async fn begin_dispatch_refuses_past_the_active_cap() {
        let fx = Fixture::new().await;
        let mut first = None;
        for lane in 0..MAX_ACTIVE_DISPATCHES {
            let begun = fx
                .begin(&format!("lane-{lane}"))
                .await
                .expect("under the cap");
            first.get_or_insert(begun);
        }
        assert_eq!(
            code(fx.begin("lane-over").await),
            Some(IssueCode::GateBlocked)
        );
        let first = first.expect("one row");
        let (id, fence) = (first.dispatch_id, first.fence);
        fx.tx(move |tx| cancel_in_tx(tx, &id, fence))
            .await
            .expect("cancel");
        assert!(
            fx.begin("lane-over").await.is_ok(),
            "terminal rows do not count"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
    async fn ledger_route_refuses_until_the_origin_is_ready() {
        let fx = Fixture::new().await;
        let request = branch_request(&fx.repo, true);
        let route = |request: v1::DispatchBranchRequest| {
            fx.tx(move |tx| crate::mesh::service::dispatch_branch(tx, &request))
        };
        let blocked = |result: Result<_, Rejection>| {
            assert_eq!(
                result.expect_err("not ready").code(),
                Some(IssueCode::GateBlocked)
            )
        };
        blocked(route(request.clone()).await);
        let lease = Duration::from_secs(600);
        let config = DispatcherConfig {
            edit_fence: Arc::new(S8EditFence),
            host: Some(fx.host()),
            lease,
            link: StubLink::new(false, false),
        };
        install(&fx.daemon, config).expect("install");
        blocked(route(request.clone()).await);
        boot_reconcile(&fx.daemon).await.expect("ready");
        let before = fx.daemon.mesh().clock().now_ms();
        let id = route(request.clone())
            .await
            .expect("staged")
            .result
            .expect("dispatch ref")
            .id;
        let row = fx.row(&id).await;
        assert_eq!(
            (
                row.state,
                row.fence,
                row.lane_id.as_str(),
                row.include_untracked
            ),
            (DispatchState::Staging, 1, LANE, true)
        );
        assert!(row.lease_expires_at_ms >= before + ms(lease));
        uncertain(route(request).await);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
    async fn a_lagged_event_stream_triggers_a_full_scan_that_drives_staging() {
        let fx = Fixture::new().await;
        let link = StubLink::new(false, false);
        let dispatcher = ready(&fx, link.clone(), DEFAULT_LEASE).await;
        let begun = fx.begin(LANE).await.expect("staging");
        dispatcher.spawn_workers();
        let (events, receiver) = broadcast::channel::<()>(1);
        events.send(()).expect("first");
        events.send(()).expect("second");
        tokio::spawn(dispatcher.clone().run_events(receiver));
        link.seen(|calls| calls.negotiate >= 1).await;
        let row = fx.row(&begun.dispatch_id).await;
        assert_eq!(
            row.state,
            DispatchState::Staging,
            "a transport error retries"
        );
        assert!(!row.dispatched_sha.is_empty(), "the snapshot was captured");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
    async fn a_closed_event_stream_scans_once_and_the_tick_drives_later_rows() {
        let fx = Fixture::new().await;
        let link = StubLink::new(false, false);
        let dispatcher = ready(&fx, link.clone(), DEFAULT_LEASE).await;
        fx.begin(LANE).await.expect("staging");
        dispatcher.spawn_workers();
        let (events, receiver) = broadcast::channel::<()>(1);
        drop(events);
        tokio::time::timeout(
            Duration::from_secs(10),
            dispatcher.clone().run_events(receiver),
        )
        .await
        .expect("the event loop exits on Closed");
        link.seen(|calls| calls.negotiate >= 1).await;
        let later = fx.begin("lane-b").await.expect("staging");
        sweep(fx.daemon.environment_id());
        link.seen(|calls| calls.negotiate >= 2).await;
        assert!(!fx.row(&later.dispatch_id).await.dispatched_sha.is_empty());
    }

    fn tombstone_receipt(
        id: &str,
        fence: u64,
        origin: &str,
        phase: v1::ReceiptPhase,
    ) -> v1::Receipt {
        v1::Receipt {
            phase: Some(phase as i32),
            result: Some(v1::Ref {
                kind: "dispatch_tombstones".into(),
                id: id.to_owned(),
                revision: fence,
                environment_id: origin.to_owned(),
            }),
            ..Default::default()
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
    async fn the_cancel_worker_settles_on_an_exact_own_tombstone_receipt_only() {
        let clock = Arc::new(crate::mesh::clock::FakeBootClock::new(0));
        let fx = Fixture::build(Some(clock.clone())).await;
        let link = StubLink::new(false, false);
        let dispatcher = ready(&fx, link.clone(), DEFAULT_LEASE).await;
        let begun = fx.started(LANE).await;
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        let origin = fx.daemon.environment_id().to_owned();
        let key = id.clone();
        fx.tx(move |tx| cancel_in_tx(tx, &key, fence))
            .await
            .expect("cancel");
        dispatcher.spawn_workers();
        let not_proof = [
            tombstone_receipt(&id, fence, "env-foreign", v1::ReceiptPhase::Completed),
            tombstone_receipt(&id, fence + 1, &origin, v1::ReceiptPhase::Completed),
            tombstone_receipt("other", fence, &origin, v1::ReceiptPhase::Completed),
            tombstone_receipt(&id, fence, &origin, v1::ReceiptPhase::Accepted),
            v1::Receipt {
                phase: Some(v1::ReceiptPhase::Completed as i32),
                ..Default::default()
            },
        ];
        for (sent, reply) in not_proof.into_iter().enumerate() {
            *link.cancel_reply.lock() = reply;
            clock.advance(RETRY * 2);
            dispatcher.wake_all();
            link.seen(|calls| calls.cancel > sent).await;
            until(&dispatcher, async || {
                !dispatcher.busy.lock().contains(&(Job::Cancel, id.clone()))
            })
            .await;
            let (state, _, _, _, proven) = status(&fx, &id).await;
            assert_eq!(
                (state.as_str(), proven),
                ("cancel_requested", None),
                "reply {sent}"
            );
        }
        *link.cancel_reply.lock() =
            tombstone_receipt(&id, fence, &origin, v1::ReceiptPhase::Completed);
        clock.advance(RETRY * 2);
        dispatcher.wake_all();
        until(&dispatcher, async || {
            status(&fx, &id).await.0 == "cancelled"
        })
        .await;
        assert!(
            status(&fx, &id).await.4.is_some(),
            "E3 recorded with the settle"
        );
        let (key, peer) = (id.clone(), "env-other-peer".to_owned());
        assert_eq!(
            fx.tx(move |tx| apply_tombstone_receipt(tx, &key, &peer, &PEER_NOISE, fence, 0))
                .await
                .expect_err("another peer")
                .code(),
            Some(IssueCode::PermissionDenied)
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
    async fn a_tombstone_decoded_before_a_revoke_and_re_pair_never_settles() {
        let clock = Arc::new(crate::mesh::clock::FakeBootClock::new(0));
        let fx = Fixture::build(Some(clock.clone())).await;
        let link = StubLink::new(false, false);
        let dispatcher = ready(&fx, link.clone(), DEFAULT_LEASE).await;
        let begun = fx.started(LANE).await;
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        let origin = fx.daemon.environment_id().to_owned();
        let key = id.clone();
        fx.tx(move |tx| cancel_in_tx(tx, &key, fence))
            .await
            .expect("cancel");
        *link.cancel_reply.lock() =
            tombstone_receipt(&id, fence, &origin, v1::ReceiptPhase::Completed);
        let barrier = fx
            .daemon
            .mesh()
            .failpoints()
            .barrier(crate::mesh::failpoint::Point::CancelAfterTombstoneDecode);
        dispatcher.spawn_workers();
        dispatcher.wake_all();
        barrier.reached().await;
        let key_b = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        exec(
            &fx,
            format!("UPDATE mesh_peer_pins SET revoked = 1 WHERE env_id = '{PEER}'"),
        )
        .await;
        exec(
            &fx,
            format!(
                "UPDATE mesh_peer_pins SET revoked = 0, ed25519_pub = x'{}', noise_x25519_pub = x'{}'
                 WHERE env_id = '{PEER}'",
                hex::encode(key_b.verifying_key().to_bytes()),
                hex::encode([5u8; 32])
            ),
        )
        .await;
        barrier.release();
        until(&dispatcher, async || {
            !dispatcher.busy.lock().contains(&(Job::Cancel, id.clone()))
        })
        .await;
        let (state, _, _, _, proven) = status(&fx, &id).await;
        assert_eq!(
            (state.as_str(), proven),
            ("cancel_requested", None),
            "decoded on the old session, the re-paired pin never settles it"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
    async fn a_late_start_reply_after_abort_start_changes_nothing() {
        let clock = Arc::new(crate::mesh::clock::FakeBootClock::new(0));
        let fx = Fixture::build(Some(clock.clone())).await;
        let link = StubLink::new(true, false);
        let dispatcher = ready(&fx, link.clone(), DEFAULT_LEASE).await;
        let id = fx.started(LANE).await.dispatch_id;
        dispatcher.spawn_workers();
        dispatcher.wake_all();
        link.seen(|calls| calls.start >= 1).await;
        clock.advance(Duration::from_millis(1_000_000));
        until(&dispatcher, async || {
            status(&fx, &id).await.0 == "cancel_requested"
        })
        .await;
        let (_, acked, origin, _, proven) = status(&fx, &id).await;
        assert_eq!(
            (acked, origin.as_deref(), proven),
            (None, Some("start_expired"), None)
        );
        assert!(
            dispatcher.busy.lock().contains(&(Job::Start, id.clone())),
            "the Start reply is still parked"
        );
        link.start_gate.add_permits(1);
        until(&dispatcher, async || {
            !dispatcher.busy.lock().contains(&(Job::Start, id.clone()))
        })
        .await;
        let (state, acked, origin, _, _) = status(&fx, &id).await;
        assert_eq!(
            (state.as_str(), acked, origin.as_deref()),
            ("cancel_requested", None, Some("start_expired"))
        );
    }

    async fn parked(fx: &Fixture, lane: &str) -> (String, u64) {
        let begun = fx.started(lane).await;
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        let (state, fence) = fx
            .tx(move |tx| force_fence_in_tx(tx, &id, fence, false, 100))
            .await
            .expect("fence");
        assert_eq!(state, DispatchState::PendingCredentialExpiry);
        (begun.dispatch_id, fence)
    }

    fn cancel_ack(id: &str, fence: u64) -> v1::PeerPayload {
        v1::PeerPayload {
            kind: Some(v1::peer_payload::Kind::CancelAck(v1::CancelAck {
                dispatch_id: id.to_owned(),
                dispatch_fence: fence,
                exit_proven: true,
                owner_epoch: 1,
                ..Default::default()
            })),
        }
    }

    #[tokio::test]
    async fn cancel_ack_on_a_parked_dispatch_waits_for_credentials() {
        let fx = Fixture::new().await;
        fx.issuance(9000).await;
        let (id, fence) = parked(&fx, LANE).await;
        let ack = cancel_ack(&id, fence - 1);
        fx.tx(move |tx| apply_peer_payload(tx, PEER, &ack, 200))
            .await
            .expect("exit proof");
        let (state, _, _, _, proven) = status(&fx, &id).await;
        assert_eq!(
            (state.as_str(), proven),
            ("pending_credential_expiry", Some(200)),
            "E3 is recorded but the credential is still outstanding"
        );
        let key = id.clone();
        let early = fx
            .tx(move |tx| force_fence_in_tx(tx, &key, fence, false, 8_999))
            .await
            .expect("recheck");
        assert_eq!(early, (DispatchState::PendingCredentialExpiry, fence));
        let key = id.clone();
        let settled = fx
            .tx(move |tx| force_fence_in_tx(tx, &key, fence, false, 9_000))
            .await
            .expect("settle");
        assert_eq!(settled, (DispatchState::Cancelled, fence));
    }

    #[tokio::test]
    async fn a_parked_dispatch_ignores_acks_for_other_fences() {
        let fx = Fixture::new().await;
        fx.issuance(9000).await;
        let first = fx.begin(LANE).await.expect("begin");
        let (id, fence) = (first.dispatch_id, first.fence);
        fx.tx(move |tx| cancel_in_tx(tx, &id, fence))
            .await
            .expect("cancel staging");
        let (id, fence) = parked(&fx, LANE).await;
        assert_eq!(fence, 3);
        for other in [fence - 2, fence, fence + 1] {
            let ack = cancel_ack(&id, other);
            let refused = fx
                .tx(move |tx| apply_peer_payload(tx, PEER, &ack, 200))
                .await;
            assert_eq!(
                refused.expect_err("other fence").code(),
                Some(IssueCode::RevisionConflict),
                "ack for fence {other}"
            );
            let (state, _, _, _, proven) = status(&fx, &id).await;
            assert_eq!(
                (state.as_str(), proven),
                ("pending_credential_expiry", None)
            );
        }
        let ack = cancel_ack(&id, fence - 1);
        fx.tx(move |tx| apply_peer_payload(tx, PEER, &ack, 200))
            .await
            .expect("exactly fence - 1");
        assert_eq!(status(&fx, &id).await.4, Some(200));
    }

    #[tokio::test]
    async fn a_repeat_force_fence_receipt_names_the_committed_fence() {
        let fx = Fixture::new().await;
        fx.issuance(9000).await;
        let begun = fx.started(LANE).await;
        let ctx = ConnCtx::from_peer_transport(crate::mesh::PeerTransport::UnixSocket);
        let request = |fence| v1::ForceFenceDispatchRequest {
            dispatch_id: begun.dispatch_id.clone(),
            dispatch_fence: fence,
            ..Default::default()
        };
        let revision = |receipt: v1::Receipt| receipt.result.expect("dispatch ref").revision;
        let first = force_fence_dispatch(&fx.daemon, &ctx, request(begun.fence))
            .await
            .expect("fence");
        assert_eq!(revision(first), begun.fence + 1);
        let repeat = force_fence_dispatch(&fx.daemon, &ctx, request(begun.fence + 1))
            .await
            .expect("repeat");
        assert_eq!(revision(repeat), begun.fence + 1, "the fence advanced once");
        assert_eq!(fx.row(&begun.dispatch_id).await.fence, begun.fence + 1);
    }

    #[tokio::test]
    async fn origin_lease_persist_is_scoped_by_dispatch_id() {
        let fx = Fixture::new().await;
        let a = fx.started(LANE).await;
        let b = fx.started("lane-b").await;
        assert_eq!((a.fence, b.fence), (1, 1), "both share fence 1");
        let id = a.dispatch_id.clone();
        let persisted = fx
            .tx(move |tx| persist_renewal(tx, &id, 1, 2_000_000, 0))
            .await
            .expect("renew");
        assert!(persisted);
        assert_eq!(fx.row(&a.dispatch_id).await.lease_expires_at_ms, 2_000_000);
        assert_eq!(fx.row(&b.dispatch_id).await.lease_expires_at_ms, 1_000_000);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
    async fn a_renewal_reply_delayed_past_origin_expiry_is_not_persisted() {
        let clock = Arc::new(crate::mesh::clock::FakeBootClock::new(0));
        let fx = Fixture::build(Some(clock.clone())).await;
        let link = StubLink::new(false, true);
        let dispatcher = ready(&fx, link.clone(), Duration::from_secs(600)).await;
        let begun = fx.started(LANE).await;
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        assert!(
            fx.tx(move |tx| ack_start(tx, &id, fence, 0))
                .await
                .expect("ack")
        );
        dispatcher.spawn_workers();
        dispatcher.wake_all();
        clock.advance(Duration::from_millis(800_000));
        link.seen(|calls| calls.renew >= 1).await;
        clock.advance(Duration::from_millis(200_001));
        link.renew_gate.add_permits(1);
        let id = begun.dispatch_id.clone();
        until(&dispatcher, async || {
            dispatcher.renew_outcome(&id).is_some()
        })
        .await;
        assert_eq!(dispatcher.renew_outcome(&id), Some(RenewOutcome::Stale));
        let (state, _, _, lease, _) = status(&fx, &id).await;
        assert_eq!((state.as_str(), lease), ("dispatched", 1_000_000));
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner"]
    async fn a_refused_renewal_stops_renewing_and_never_settles_the_row() {
        let clock = Arc::new(crate::mesh::clock::FakeBootClock::new(0));
        let fx = Fixture::build(Some(clock.clone())).await;
        let link = StubLink::new(false, false);
        link.refuse_renew.store(true, Ordering::Release);
        let dispatcher = ready(&fx, link.clone(), Duration::from_secs(600)).await;
        let begun = fx.started(LANE).await;
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        assert!(
            fx.tx(move |tx| ack_start(tx, &id, fence, 0))
                .await
                .expect("ack")
        );
        clock.advance(Duration::from_millis(800_000));
        dispatcher.clone().renew_pass().await;
        let id = begun.dispatch_id.clone();
        until(&dispatcher, async || {
            dispatcher.renew_outcome(&id).is_some()
                && !dispatcher.busy.lock().contains(&(Job::Renew, id.clone()))
        })
        .await;
        assert_eq!(
            dispatcher.renew_outcome(&id),
            Some(RenewOutcome::Refused(Code::FailedPrecondition))
        );
        clock.advance(2 * RETRY);
        dispatcher.clone().renew_pass().await;
        assert!(
            !dispatcher.busy.lock().contains(&(Job::Renew, id.clone())),
            "a refused fence is not renewed again"
        );
        assert_eq!(link.calls.borrow().renew, 1);
        let (state, _, origin, lease, proven) = status(&fx, &id).await;
        assert_eq!(
            (state.as_str(), origin, lease, proven),
            ("dispatched", None, 1_000_000, None),
            "a refusal never fails, aborts or orphans the dispatch"
        );
    }

    /// A staged `origin_return` attempt carrying exactly this dispatch's binding.
    async fn staged_attempt(fx: &Fixture, begun: &Begun, attempt: &str, tip: &str) {
        let (id, attempt, tip) = (
            begun.dispatch_id.clone(),
            attempt.to_owned(),
            tip.to_owned(),
        );
        let (env, fence) = (fx.daemon.environment_id().to_owned(), begun.fence as i64);
        fx.tx(move |tx| {
            tx.sql()
                .execute(
                    "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state, tip_sha,
                       origin_env_id, repo_id, owner_epoch, dispatch_fence, ref_name)
                     VALUES (?1, ?2, 'origin_return', 'staged', ?3, ?4, 'repo', 1, ?5, ?6)",
                    params![id, attempt, tip, env, fence, out_ref(&id)],
                )
                .map(drop)
                .map_err(sql_err)
        })
        .await
        .expect("staged attempt");
    }

    fn out(fx: &Fixture, attempt: &str, tip: &str) -> ReturnKind {
        ReturnKind::Out {
            attempt_id: attempt.into(),
            result_head_sha: tip.into(),
            repo_common_dir: fx.repo.join(".git").to_string_lossy().into_owned(),
        }
    }

    async fn claim_as(
        fx: &Fixture,
        begun: &Begun,
        return_id: &str,
        kind: ReturnKind,
    ) -> Result<Recorded, Rejection> {
        let owned = claim(fx, &fx.row(&begun.dispatch_id).await);
        let rid = return_id.to_owned();
        fx.tx(move |tx| claim_return(tx, PEER, &owned.borrow(), &rid, &kind))
            .await
    }

    fn exit_notice(id: &str, fence: u64) -> v1::PeerPayload {
        v1::PeerPayload {
            kind: Some(v1::peer_payload::Kind::CancelAck(v1::CancelAck {
                dispatch_id: id.to_owned(),
                dispatch_fence: fence,
                exit_proven: true,
                owner_epoch: 1,
                ..Default::default()
            })),
        }
    }

    async fn apply(fx: &Fixture, payload: v1::PeerPayload, now: i64) {
        fx.tx(move |tx| apply_peer_payload(tx, PEER, &payload, now))
            .await
            .expect("applied");
    }

    #[tokio::test]
    async fn apply_peer_payload_settles_inside_the_callers_transaction() {
        let fx = Fixture::new().await;
        let begun = fx.started(LANE).await;
        let beat = v1::PeerPayload {
            kind: Some(v1::peer_payload::Kind::DispatchHeartbeat(
                v1::DispatchHeartbeat {
                    dispatch_id: begun.dispatch_id.clone(),
                    dispatch_fence: begun.fence,
                    state: "running".into(),
                    owner_epoch: 1,
                    ..Default::default()
                },
            )),
        };
        let rolled_back = beat.clone();
        let aborted = fx
            .tx(move |tx| {
                apply_peer_payload(tx, PEER, &rolled_back, 77)?;
                Err::<(), _>(issue(IssueCode::Unsupported))
            })
            .await;
        assert!(aborted.is_err());
        let (state, acked, ..) = status(&fx, &begun.dispatch_id).await;
        assert_eq!(
            (state.as_str(), acked),
            ("dispatched", None),
            "the caller's rollback undoes it"
        );
        apply(&fx, beat, 77).await;
        let (state, acked, ..) = status(&fx, &begun.dispatch_id).await;
        assert_eq!(
            (state.as_str(), acked),
            ("running", Some(77)),
            "a running heartbeat acks the Start in the caller's tx"
        );
    }

    #[tokio::test]
    async fn exit_notices_fail_a_live_lane_but_never_a_claimed_return() {
        let fx = Fixture::new().await;
        let running = fx.started(LANE).await;
        apply(&fx, exit_notice(&running.dispatch_id, running.fence), 5).await;
        let (state, .., proven) = status(&fx, &running.dispatch_id).await;
        assert_eq!(
            (state.as_str(), proven),
            ("failed", Some(5)),
            "E3 with the failure"
        );

        let claimed = fx.started("lane-b").await;
        staged_attempt(&fx, &claimed, "att1", &"c".repeat(40)).await;
        claim_as(&fx, &claimed, "r1", out(&fx, "att1", &"c".repeat(40)))
            .await
            .expect("claim");
        apply(&fx, exit_notice(&claimed.dispatch_id, claimed.fence), 6).await;
        let (state, .., proven) = status(&fx, &claimed.dispatch_id).await;
        assert_eq!(
            (state.as_str(), proven),
            ("completing", Some(6)),
            "the return settles a completing row; the notice only records E3"
        );

        let expired = fx.started("lane-c").await;
        let (id, fence) = (expired.dispatch_id.clone(), expired.fence);
        fx.tx(move |tx| abort_start(tx, &id, fence, CancelOrigin::StartExpired, i64::MAX))
            .await
            .expect("abort");
        apply(&fx, exit_notice(&expired.dispatch_id, expired.fence), 7).await;
        let (state, _, origin, ..) = status(&fx, &expired.dispatch_id).await;
        assert_eq!(
            (state.as_str(), origin.as_deref()),
            ("failed", Some("start_expired")),
            "an origin-initiated cancel settles failed"
        );
    }

    #[tokio::test]
    async fn a_different_return_after_a_claim_is_refused() {
        let fx = Fixture::new().await;
        let begun = fx.started(LANE).await;
        assert_eq!(
            claim_as(&fx, &begun, "r1", ReturnKind::NoChange).await,
            Ok(Recorded::Fresh)
        );
        assert_eq!(
            claim_as(&fx, &begun, "r1", ReturnKind::NoChange).await,
            Ok(Recorded::Replay),
            "the same return replays"
        );
        let refused = claim_as(&fx, &begun, "r2", ReturnKind::NoChange).await;
        assert_eq!(
            refused.expect_err("another return").code(),
            Some(IssueCode::IdempotencyConflict)
        );
        let owned = claim(&fx, &fx.row(&begun.dispatch_id).await);
        let rejected = fx
            .tx(move |tx| reject_return(tx, PEER, &owned.borrow(), "r2", "late"))
            .await;
        assert!(rejected.is_err(), "nor can another return reject it");
        let row = fx.row(&begun.dispatch_id).await;
        assert_eq!(row.state, DispatchState::NoChange);
        assert_eq!(row.return_id.as_deref(), Some("r1"));
        assert_eq!(row.failure_reason, None);
    }

    #[tokio::test]
    async fn a_pin_revoked_during_quarantine_refuses_the_claim() {
        let fx = Fixture::new().await;
        let begun = fx.started(LANE).await;
        let tip = "c".repeat(40);
        staged_attempt(&fx, &begun, "att1", &tip).await;
        fx.sql(
            "UPDATE mesh_peer_pins SET revoked = 1 WHERE env_id = ?1",
            PEER.into(),
        )
        .await;
        let refused = claim_as(&fx, &begun, "r1", out(&fx, "att1", &tip)).await;
        assert_eq!(
            refused.expect_err("revoked").code(),
            Some(IssueCode::PermissionDenied)
        );
        let row = fx.row(&begun.dispatch_id).await;
        assert_eq!(
            (row.state, row.return_id),
            (DispatchState::Dispatched, None)
        );
        fx.sql(
            "UPDATE mesh_peer_pins SET revoked = 0 WHERE env_id = ?1",
            PEER.into(),
        )
        .await;
        let wrong_tip = claim_as(&fx, &begun, "r1", out(&fx, "att1", &"e".repeat(40))).await;
        assert!(wrong_tip.is_err(), "the attempt binding includes its tip");
        assert_eq!(
            claim_as(&fx, &begun, "r1", out(&fx, "att1", &tip)).await,
            Ok(Recorded::Fresh),
            "the same claim from a pinned peer succeeds"
        );
        let row = fx.row(&begun.dispatch_id).await;
        assert_eq!(row.state, DispatchState::Completing);
        assert_eq!(row.return_attempt_id.as_deref(), Some("att1"));
    }

    #[test]
    fn two_repos_sharing_a_repo_id_get_distinct_import_roots() {
        let root = TempRoot(PathBuf::from(format!(
            "/tmp/akd-imp-{}",
            uuid::Uuid::now_v7().simple()
        )));
        let layout = LaneLayout::new(&root.0).expect("layout");
        let a = layout.import_repo(Path::new("/srv/a/.git")).expect("a");
        let b = layout.import_repo(Path::new("/srv/b/.git")).expect("b");
        assert_ne!(a, b);
        assert_eq!(
            a,
            layout.import_repo(Path::new("/srv/a/.git")).expect("again")
        );
        for imp in [&a, &b] {
            assert_eq!(imp.parent(), Some(layout.work_root.join("imp").as_path()));
            let name = imp.file_name().and_then(|n| n.to_str()).expect("name");
            assert_eq!(name.len(), 32 + ".git".len(), "{name}");
        }
    }

    #[test]
    fn a_symlinked_work_root_resolves_to_its_canonical_path() {
        let root = TempRoot(PathBuf::from(format!(
            "/tmp/akd-lnk-{}",
            uuid::Uuid::now_v7().simple()
        )));
        let real = root.0.join("real");
        std::fs::create_dir_all(&real).expect("real");
        let link = root.0.join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let layout = LaneLayout::new(&link).expect("layout");
        let real = std::fs::canonicalize(&real).expect("canonical");
        assert_eq!(layout.work_root, real);
        let mirror = layout.mirror("env-o", "repo").expect("mirror");
        assert!(mirror.starts_with(&real), "{}", mirror.display());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_cancel_ack_while_reserved_records_proof_and_the_rollback_terminalizes() {
        let fx = Fixture::new().await;
        let (begun, head) = dispatched_at_head(&fx, LANE).await;
        staged_attempt(&fx, &begun, "att1", &head).await;
        claim_as(&fx, &begun, "r1", out(&fx, "att1", &head))
            .await
            .expect("claim");
        fx.sql(
            "UPDATE remote_dispatches SET promotion_state = 'reserved', target_ref = 'refs/akort/lanes/lane-a',
               expected_old_sha = '0000000000000000000000000000000000000000', candidate_sha = result_head_sha
             WHERE dispatch_id = ?1",
            begun.dispatch_id.clone(),
        )
        .await;
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        fx.tx(move |tx| cancel_in_tx(tx, &id, fence))
            .await
            .expect("cancel");
        apply(&fx, exit_notice(&begun.dispatch_id, begun.fence), 9).await;
        let row = fx.row(&begun.dispatch_id).await;
        let (_, _, origin, _, proven) = status(&fx, &begun.dispatch_id).await;
        assert_eq!(
            (row.state, row.promotion_state, proven, origin.as_deref()),
            (
                DispatchState::CancelRequested,
                PromotionState::Reserved,
                Some(9),
                Some("user")
            ),
            "E3 recorded; the reservation is the Promoter's to settle"
        );
        let _dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let row = fx.row(&begun.dispatch_id).await;
        assert_eq!(
            (row.state, row.promotion_state),
            (DispatchState::Cancelled, PromotionState::RolledBack),
            "boot settles the reservation; its rollback terminalizes"
        );
        assert!(host_git(&fx.repo, &["for-each-ref", "refs/akort/lanes"]).is_empty());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn cancel_before_reserve_terminalizes_only_with_the_claimed_return_as_evidence() {
        let fx = Fixture::new().await;
        let (claimed, head) = dispatched_at_head(&fx, LANE).await;
        staged_attempt(&fx, &claimed, "att1", &head).await;
        claim_as(&fx, &claimed, "r1", out(&fx, "att1", &head))
            .await
            .expect("claim");
        let host = fx.host();
        let imp = host.layout.import_repo(&fx.repo.join(".git")).expect("imp");
        host.owned_repo(&imp, vec![fx.repo.join(".git/objects")])
            .expect("import root");
        let unclaimed = fx.started("lane-b").await;
        for begun in [&claimed, &unclaimed] {
            let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
            fx.tx(move |tx| cancel_in_tx(tx, &id, fence))
                .await
                .expect("cancel");
        }
        let id = unclaimed.dispatch_id.clone();
        let forced = fx
            .tx(move |tx| {
                let current = row(tx, &id)?;
                transition(tx, &current, DispatchState::Cancelled)
            })
            .await;
        assert!(
            forced.is_err(),
            "no E2/E3: the trigger refuses the terminal write"
        );

        let _dispatcher = ready(&fx, StubLink::new(false, false), DEFAULT_LEASE).await;
        let settled = fx.row(&claimed.dispatch_id).await;
        let (.., proven) = status(&fx, &claimed.dispatch_id).await;
        assert_eq!(
            (settled.state, settled.promotion_state, proven),
            (DispatchState::Cancelled, PromotionState::RolledBack, None),
            "the claimed return (E2) is the evidence"
        );
        let untouched = fx.row(&unclaimed.dispatch_id).await;
        assert_eq!(
            (untouched.state, untouched.promotion_state),
            (DispatchState::CancelRequested, PromotionState::None),
            "a row that never reached completing waits for E3"
        );
    }
}
