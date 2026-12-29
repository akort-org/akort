//! B8 · Pattern B remote commands: `ExecReserved` before exec, leases, logs gated by `read_proof`.
//!
//! The executor (the dispatch's peer) runs commands its origin asks for. `RunRemoteCommandRequest` is
//! a receipt-ledger command keyed by [`command_request_id`]; admission binds the row to the lane's exact
//! slot claim and persists the exec spec and request digest. Only an accepted receipt whose digest matches
//! reaches the `exec_reserved → running` claim, which rechecks the pin, the dispatch tuple and the lease and
//! execs the persisted spec. Process records are admitted only while the lane is `running` at its fence and
//! slot, and the gate byte only under the dispatch's G3 lock ([`CommandLedger::release_gate`]). Once the lane
//! leaves `running`, [`drain_attached`] proves every attached command exited; a reopen proves surviving runs
//! exited ([`boot_reconcile`]) and marks every unfinished row `exec_uncertain`: never rerun.

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};

use parking_lot::Mutex;
use prost::Message;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tokio_stream::Stream;
use tonic::{Request, Status};

use super::lane_process::{self, GatePermit, LaneLauncher, ProcLedger, RunCgroup, RunLimits};
use super::read_auth::{self, ReadAuthorized, ReadRequest};
use super::{ConnCtx, ProcIdentity, ProcState, Scope, conn_ctx, peer_lane};
use crate::Io;
use crate::containment::{ContainmentPolicy, SpawnIo, WorkerSandboxSpec};
use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, Rejection, gate_blocked, issue, issue_status, not_found};
use crate::mesh::DaemonCore;
use crate::storage::{Accepted, Decision, Tx};
use crate::v1;
use crate::v1::IssueCode;

pub type LogStream = Pin<Box<dyn Stream<Item = Result<v1::LogChunk, Status>> + Send + 'static>>;

const MAX_ARGS: usize = 256;
const MAX_ARGV_BYTES: usize = 64 * 1024;
/// Captured output beyond this is dropped; the command still runs to its exit proof.
const MAX_LOG_BYTES: u64 = 16 << 20;
const LOG_CHUNK: usize = 64 * 1024;

/// The signed `method` of a log read is always the full gRPC path.
pub const LOGS_METHOD: &str = "/akort.v1.PeerMeshService/StreamRemoteCommandLogs";
const LOG_PAGE: usize = 256;

pub const STATE_EXEC_RESERVED: &str = "exec_reserved";
pub const STATE_RUNNING: &str = "running";
pub const STATE_EXITED: &str = "exited";
pub const STATE_FAILED: &str = "failed";
pub const STATE_EXEC_UNCERTAIN: &str = "exec_uncertain";

/// Unfinished commands one lane may hold; `reserve_exec` refuses past it.
pub const MAX_ATTACHED_COMMANDS: usize = 16;

/// The lane state that admits commands; any other state closes admission.
const LANE_RUNNING: &str = "running";

/// SQL: the lane `w` still admits the `remote_commands` row `c` (running at its fence, epoch, origin and slot claim), plus `extra`.
fn lane_admits(extra: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM dispatch_worktrees w
           WHERE w.dispatch_id = c.dispatch_id AND w.state = '{LANE_RUNNING}' AND w.origin_env_id = c.peer_env_id
             AND w.owner_epoch = c.owner_epoch AND w.dispatch_fence = c.dispatch_fence
             AND w.slot_id = c.slot_claim{extra})"
    )
}

/// The ledger key for one command, identical on every retry; v7-shaped like `peer_client_request_id`.
pub fn command_request_id(origin_env_id: &str, command_id: &str) -> String {
    let mut digest = Sha256::new();
    for part in [
        b"akort-remote-command-v1".as_slice(),
        origin_env_id.as_bytes(),
        command_id.as_bytes(),
    ] {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part);
    }
    let bytes: [u8; 16] = digest.finalize()[..16].try_into().unwrap_or_default();
    uuid::Builder::from_bytes(bytes)
        .with_version(uuid::Version::SortRand)
        .with_variant(uuid::Variant::RFC4122)
        .into_uuid()
        .to_string()
}

/// What a log read proof signs as `request_sha256`: the request with `read_proof` cleared.
pub fn logs_request_sha256(request: &v1::RemoteCommandLogRequest) -> [u8; 32] {
    let mut bare = request.clone();
    bare.read_proof = None;
    Sha256::digest(bare.encode_to_vec()).into()
}

/// The persisted `request_sha256`: the whole request, the same bytes its idempotency digest covers.
fn request_sha256(request: &v1::RunRemoteCommandRequest) -> [u8; 32] {
    Sha256::digest(request.encode_to_vec()).into()
}

/// The persisted `exec_spec`: what the claim execs, never the caller's copy.
fn exec_spec(request: &v1::RunRemoteCommandRequest) -> Vec<u8> {
    v1::RunRemoteCommandRequest {
        meta: None,
        ..request.clone()
    }
    .encode_to_vec()
}

/// Per-command append notifications, so a live log stream waits instead of polling.
static APPENDS: LazyLock<Mutex<HashMap<String, watch::Sender<u64>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn appends(command_id: &str) -> watch::Receiver<u64> {
    APPENDS
        .lock()
        .entry(command_id.to_owned())
        .or_insert_with(|| watch::channel(0).0)
        .subscribe()
}

/// Called after each committed log append and once more at exit.
pub fn notify_appended(command_id: &str, ordinal: u64) {
    if let Some(sender) = APPENDS.lock().get(command_id) {
        sender.send_replace(ordinal);
    }
}

/// Drops a finished command's notifier; open streams see the sender close and end.
pub fn forget(command_id: &str) {
    APPENDS.lock().remove(command_id);
}

/// `(state dir, dispatch id)`: one daemon's dispatch, even with several daemons in one process.
type AttachedKey = (PathBuf, String);

/// Live attached launchers per dispatch (the `RUNNING` registry) that [`drain_attached`] joins.
static ATTACHED: LazyLock<Mutex<HashMap<AttachedKey, watch::Sender<usize>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn attached_key(daemon: &DaemonCore, dispatch_id: &str) -> AttachedKey {
    (daemon.state_dir().to_path_buf(), dispatch_id.to_owned())
}

/// One attached launcher, registered before its exec claim and released when its task ends.
pub(crate) struct Attached(AttachedKey);

pub(crate) fn attach(daemon: &DaemonCore, dispatch_id: &str) -> Attached {
    let key = attached_key(daemon, dispatch_id);
    ATTACHED
        .lock()
        .entry(key.clone())
        .or_insert_with(|| watch::channel(0).0)
        .send_modify(|live| *live += 1);
    Attached(key)
}

impl Drop for Attached {
    fn drop(&mut self) {
        let mut registry = ATTACHED.lock();
        let Some(live) = registry.get(&self.0) else {
            return;
        };
        live.send_modify(|live| *live = live.saturating_sub(1));
        if *live.borrow() == 0 {
            registry.remove(&self.0);
        }
    }
}

/// Unfinished runs from before this open are uncertain; they are never re-executed.
pub fn recover_uncertain(sql: &Connection) -> rusqlite::Result<usize> {
    sql.execute(
        "UPDATE remote_commands SET state = ?1 WHERE state IN (?2, ?3)",
        params![STATE_EXEC_UNCERTAIN, STATE_EXEC_RESERVED, STATE_RUNNING],
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommandRow {
    peer_env_id: String,
    owner_epoch: u64,
    dispatch_fence: u64,
    state: String,
}

fn command_row(sql: &Connection, command_id: &str) -> rusqlite::Result<Option<CommandRow>> {
    sql.query_row(
        "SELECT peer_env_id, owner_epoch, dispatch_fence, state FROM remote_commands WHERE command_id = ?1",
        params![command_id],
        |row| {
            Ok(CommandRow {
                peer_env_id: row.get(0)?,
                owner_epoch: row.get::<_, i64>(1)? as u64,
                dispatch_fence: row.get::<_, i64>(2)? as u64,
                state: row.get(3)?,
            })
        },
    )
    .optional()
}

fn log_page(
    sql: &Connection,
    command_id: &str,
    after: u64,
) -> rusqlite::Result<Vec<(u64, Vec<u8>, i64)>> {
    let mut statement = sql.prepare_cached(
        "SELECT ordinal, body, created_at_ms FROM remote_command_logs
         WHERE command_id = ?1 AND ordinal > ?2 ORDER BY ordinal LIMIT ?3",
    )?;
    statement
        .query_map(params![command_id, after as i64, LOG_PAGE as i64], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get(1)?, row.get(2)?))
        })?
        .collect()
}

fn still_authorized(daemon: &DaemonCore, authorized: &ReadAuthorized) -> Result<(), Status> {
    let now = u64::try_from(daemon.mesh().clock().now_ms()).unwrap_or(u64::MAX);
    if !authorized.is_current(daemon.mesh()) || now >= authorized.expires_at_ms {
        return Err(Status::permission_denied("log read authorization ended"));
    }
    Ok(())
}

/// The origin's (or its device's) log tail: proof first, then the fence tuple, then every frame rechecked at emission.
pub async fn stream_remote_command_logs(
    daemon: &Arc<AkortDaemon>,
    request: Request<v1::RemoteCommandLogRequest>,
) -> Result<LogStream, Status> {
    let ctx: ConnCtx = conn_ctx(&request);
    let actor = super::forward::caller(daemon, &request, &ctx).await?;
    let request = request.into_inner();
    let proof = request
        .read_proof
        .clone()
        .ok_or_else(|| Status::unauthenticated("read_proof is required"))?;
    let request_sha256 = logs_request_sha256(&request);
    let scope_digest =
        read_auth::remote_command_logs_scope_digest(daemon.environment_id(), &request);
    let read = ReadRequest {
        method: LOGS_METHOD,
        request_sha256: &request_sha256,
        scope: Scope::Logs,
        scope_digest: &scope_digest,
    };
    let authorized = read_auth::verify_read_proof(daemon, &ctx, &actor, &proof, read).await?;
    // A revoke between verification and this subscribe fails the `still_authorized` check below.
    let authz = daemon.mesh().subscribe_authz(&authorized.device_id);
    still_authorized(daemon, &authorized)?;
    let command_id = request.command_id.clone();
    let row = {
        let command_id = command_id.clone();
        daemon
            .query_ledger(move |sql| Ok(command_row(sql, &command_id)?))
            .await?
            .ok_or_else(|| Status::not_found("no such remote command"))?
    };
    if let Some(peer) = &ctx.mesh_peer
        && peer.env_id != row.peer_env_id
    {
        return Err(Status::permission_denied(
            "logs are readable only by the command's origin",
        ));
    }
    if (row.owner_epoch, row.dispatch_fence) != (request.owner_epoch, request.dispatch_fence) {
        return Err(Status::permission_denied("stale fence for this command"));
    }
    let (sender, receiver) = tokio::sync::mpsc::channel(LOG_PAGE);
    let tail = LogTail {
        daemon: daemon.core().clone(),
        authorized: authorized.clone(),
        appended: appends(&command_id),
        command_id,
        fence: (row.owner_epoch, row.dispatch_fence),
        after: request.after_ordinal,
    };
    tokio::spawn(async move {
        if let Err(status) = tail.pump(&sender).await {
            let _ = sender.send(Err(status)).await;
        }
    });
    Ok(emit(daemon.core().clone(), authorized, authz, receiver))
}

/// The outbound log stream: queued frames are rechecked as they leave, and a revoke drops everything still buffered.
fn emit(
    daemon: Arc<DaemonCore>,
    authorized: ReadAuthorized,
    authz: watch::Receiver<u64>,
    queued: tokio::sync::mpsc::Receiver<Result<v1::LogChunk, Status>>,
) -> LogStream {
    Box::pin(super::revocable(
        authz,
        AtEmission {
            daemon,
            authorized,
            queued: Some(tokio_stream::wrappers::ReceiverStream::new(queued)),
        },
    ))
}

/// Ends the stream with `PERMISSION_DENIED` at the first frame emitted at or past expiry or after an authz change.
struct AtEmission {
    daemon: Arc<DaemonCore>,
    authorized: ReadAuthorized,
    queued: Option<tokio_stream::wrappers::ReceiverStream<Result<v1::LogChunk, Status>>>,
}

impl Stream for AtEmission {
    type Item = Result<v1::LogChunk, Status>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let Some(queued) = this.queued.as_mut() else {
            return Poll::Ready(None);
        };
        let frame = std::task::ready!(Pin::new(queued).poll_next(cx));
        if let Some(Ok(_)) = &frame
            && let Err(status) = still_authorized(&this.daemon, &this.authorized)
        {
            this.queued = None;
            return Poll::Ready(Some(Err(status)));
        }
        Poll::Ready(frame)
    }
}

struct LogTail {
    daemon: Arc<DaemonCore>,
    authorized: ReadAuthorized,
    appended: watch::Receiver<u64>,
    command_id: String,
    fence: (u64, u64),
    after: u64,
}

impl LogTail {
    /// Pages committed rows, then waits on the append notifier while the command can still write.
    /// Ends when the command is settled and drained, the reader goes away, or authorization lapses.
    async fn pump(
        mut self,
        out: &tokio::sync::mpsc::Sender<Result<v1::LogChunk, Status>>,
    ) -> Result<(), Status> {
        loop {
            let (rows, current) = {
                let (command_id, after) = (self.command_id.clone(), self.after);
                self.daemon
                    .query_ledger(move |sql| {
                        Ok((
                            log_page(sql, &command_id, after)?,
                            command_row(sql, &command_id)?,
                        ))
                    })
                    .await?
            };
            let drained = rows.len() < LOG_PAGE;
            for (ordinal, data, created_at_ms) in rows {
                still_authorized(&self.daemon, &self.authorized)?;
                self.after = ordinal;
                let chunk = v1::LogChunk {
                    r#ref: None,
                    process_id: self.command_id.clone(),
                    ordinal,
                    data,
                    captured_at: Some(prost_types::Timestamp {
                        seconds: created_at_ms.div_euclid(1000),
                        nanos: (created_at_ms.rem_euclid(1000) * 1_000_000) as i32,
                    }),
                    owner_epoch: self.fence.0,
                    dispatch_fence: self.fence.1,
                };
                if out.send(Ok(chunk)).await.is_err() {
                    return Ok(());
                }
            }
            if !drained {
                continue;
            }
            let live = current
                .as_ref()
                .is_some_and(|c| c.state == STATE_EXEC_RESERVED || c.state == STATE_RUNNING);
            if !live {
                return Ok(());
            }
            still_authorized(&self.daemon, &self.authorized)?;
            let expires_at_ms = i64::try_from(self.authorized.expires_at_ms).unwrap_or(i64::MAX);
            let clock = self.daemon.mesh().clock().clone();
            tokio::select! {
                changed = self.appended.changed() => {
                    if changed.is_err() {
                        // `forget` runs only after the terminal state commits, so the next pass ends.
                        self.appended = appends(&self.command_id);
                    }
                }
                _ = clock.realtime_deadline(expires_at_ms) => {}
                () = out.closed() => return Ok(()),
            }
        }
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 120
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn check_request(request: &v1::RunRemoteCommandRequest) -> Result<(), Rejection> {
    let argv_bytes: usize = request.argv.iter().map(String::len).sum();
    let ok = valid_id(&request.command_id)
        && valid_id(&request.dispatch_id)
        && !request.argv.is_empty()
        && !request.argv[0].is_empty()
        && request.argv.len() <= MAX_ARGS
        && argv_bytes <= MAX_ARGV_BYTES;
    match ok {
        true => Ok(()),
        false => Err(issue(IssueCode::InvalidArgument)),
    }
}

/// The admitting lane's state and slot claim, read beside [`peer_lane::current_fence`].
fn lane_admission(
    sql: &Connection,
    dispatch_id: &str,
) -> rusqlite::Result<Option<(String, String)>> {
    sql.query_row(
        "SELECT state, slot_id FROM dispatch_worktrees WHERE dispatch_id = ?1",
        params![dispatch_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
}

/// Admission, committed before any exec: dispatch lease, lane `running` at the fence and slot, the cap; records claim, spec, digest.
pub(crate) fn reserve_exec(tx: &mut Tx, request: &v1::RunRemoteCommandRequest) -> Decision {
    check_request(request)?;
    let lease = tx
        .get::<v1::Lease>(&request.lease_id)
        .cloned()
        .ok_or_else(not_found)?;
    if lease.holder_id != request.dispatch_id {
        return Err(issue(IssueCode::PermissionDenied));
    }
    if lease.fence != request.lease_fence {
        return Err(crate::error::revision_conflict(lease.fence));
    }
    let uncertain = |_| issue(IssueCode::OwnershipUncertain);
    let (origin, epoch, fence) = peer_lane::current_fence(tx.sql(), &request.dispatch_id)
        .map_err(|_| issue(IssueCode::OwnershipUncertain))?
        .ok_or_else(not_found)?;
    if fence != request.dispatch_fence {
        return Err(crate::error::revision_conflict(fence));
    }
    let lane_ref = v1::Ref {
        kind: "dispatch_worktrees".into(),
        id: request.dispatch_id.clone(),
        revision: fence,
        environment_id: tx.env.to_owned(),
    };
    let (state, slot_claim) = lane_admission(tx.sql(), &request.dispatch_id)
        .map_err(uncertain)?
        .ok_or_else(not_found)?;
    if state != LANE_RUNNING || slot_claim.is_empty() {
        return Err(gate_blocked(lane_ref, 0));
    }
    let unfinished: i64 = tx
        .sql()
        .query_row(
            "SELECT COUNT(*) FROM remote_commands WHERE dispatch_id = ?1 AND state IN (?2, ?3)",
            params![request.dispatch_id, STATE_EXEC_RESERVED, STATE_RUNNING],
            |row| row.get(0),
        )
        .map_err(uncertain)?;
    let unfinished = u64::try_from(unfinished).unwrap_or(u64::MAX);
    if unfinished >= MAX_ATTACHED_COMMANDS as u64 {
        return Err(gate_blocked(lane_ref, unfinished));
    }
    let cursor = i64::try_from(tx.next_cursor).unwrap_or(i64::MAX);
    let now = tx.now.timestamp_millis();
    let inserted = tx
        .sql()
        .execute(
            "INSERT INTO remote_commands (command_id, mission_id, lane_id, peer_env_id, owner_epoch,
               dispatch_fence, lease_id, lease_fence, state, updated_cursor, exec_reserved_at_ms,
               dispatch_id, slot_claim, exec_spec, request_sha256)
             VALUES (?1, '', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT (command_id) DO NOTHING",
            params![
                request.command_id,
                request.lane_id,
                origin,
                epoch as i64,
                fence as i64,
                request.lease_id,
                request.lease_fence as i64,
                STATE_EXEC_RESERVED,
                cursor,
                now,
                request.dispatch_id,
                slot_claim,
                exec_spec(request),
                request_sha256(request).as_slice(),
            ],
        )
        .map_err(uncertain)?;
    if inserted != 1 {
        // A different request id for an existing command: never a second reservation.
        return Err(issue(IssueCode::IdempotencyConflict));
    }
    Ok(Accepted::intent(
        fence,
        Some(v1::Ref {
            kind: "remote_commands".into(),
            id: request.command_id.clone(),
            revision: fence,
            environment_id: tx.env.to_owned(),
        }),
    ))
}

async fn write<R: Send + 'static>(
    daemon: &DaemonCore,
    apply: impl FnOnce(&Connection, i64) -> rusqlite::Result<R> + Send + 'static,
) -> Result<R, Status> {
    daemon
        .host(move |tx| {
            let cursor = i64::try_from(tx.next_cursor).unwrap_or(i64::MAX);
            apply(tx.sql(), cursor).map_err(|_| issue(IssueCode::OwnershipUncertain))
        })
        .await?
        .map_err(issue_status)
}

/// The single exec right: digest, live pin, admitting lane with an unexpired lease, held lease; returns the persisted spec.
async fn claim_exec(
    daemon: &DaemonCore,
    request: &v1::RunRemoteCommandRequest,
) -> Result<Option<v1::RunRemoteCommandRequest>, Status> {
    if !peer_lane::lanes_ready(daemon) {
        return Err(Status::unavailable("peer lanes are reconciling after boot"));
    }
    let (id, digest) = (request.command_id.clone(), request_sha256(request));
    let clock = daemon.mesh().clock().clone();
    daemon
        .host(move |tx| {
            let uncertain = |_| issue(IssueCode::OwnershipUncertain);
            let wnow = clock.now_ms();
            let reserved: Option<(String, String, i64, Vec<u8>)> = tx
                .sql()
                .query_row(
                    &format!(
                        "SELECT c.dispatch_id, c.lease_id, c.lease_fence, c.exec_spec FROM remote_commands c
                         JOIN mesh_peer_pins p ON p.env_id = c.peer_env_id AND p.revoked = 0
                         WHERE c.command_id = ?1 AND c.state = ?2 AND c.request_sha256 = ?3 AND {}",
                        lane_admits(" AND w.lease_expires_at > ?4")
                    ),
                    params![id, STATE_EXEC_RESERVED, digest.as_slice(), wnow],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(uncertain)?;
            let Some((dispatch_id, lease_id, lease_fence, spec)) = reserved else {
                return Ok(None);
            };
            let held = tx.get::<v1::Lease>(&lease_id).is_some_and(|lease| {
                lease.holder_id == dispatch_id && i64::try_from(lease.fence) == Ok(lease_fence)
            });
            if !held {
                return Ok(None);
            }
            let spec = v1::RunRemoteCommandRequest::decode(spec.as_slice())
                .map_err(|_| issue(IssueCode::OwnershipUncertain))?;
            let cursor = i64::try_from(tx.next_cursor).unwrap_or(i64::MAX);
            let claimed = tx
                .sql()
                .execute(
                    "UPDATE remote_commands SET state = ?2, updated_cursor = ?3 WHERE command_id = ?1 AND state = ?4",
                    params![id, STATE_RUNNING, cursor, STATE_EXEC_RESERVED],
                )
                .map_err(uncertain)?;
            Ok((claimed == 1).then_some(spec))
        })
        .await?
        .map_err(issue_status)
}

/// The executor's RPC: reservation first (a retry replays its receipt), then at most one exec, only for an accepted receipt.
pub async fn run_remote_command(
    daemon: &Arc<AkortDaemon>,
    request: Request<v1::RunRemoteCommandRequest>,
) -> Result<v1::Receipt, Status> {
    let ctx = conn_ctx(&request);
    let origin = ctx
        .mesh_peer
        .as_ref()
        .map(|peer| peer.env_id.clone())
        .ok_or_else(|| Status::permission_denied("remote commands come only from a mesh peer"))?;
    let actor = super::forward::caller(daemon, &request, &ctx).await?;
    let request = request.into_inner();
    let expected = command_request_id(&origin, &request.command_id);
    if request
        .meta
        .as_ref()
        .map(|meta| meta.client_request_id.as_str())
        != Some(expected.as_str())
    {
        return Err(Status::invalid_argument(
            "meta.client_request_id must be command_request_id(origin, command_id)",
        ));
    }
    if !peer_lane::lanes_ready(daemon) {
        return Err(issue_status(issue(IssueCode::GateBlocked)));
    }
    let receipt = daemon.submit_from(&actor, &ctx, request.clone()).await?;
    if receipt.issue.is_some() || receipt.phase == Some(v1::ReceiptPhase::Rejected as i32) {
        return Ok(receipt);
    }
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    daemon
        .mesh()
        .failpoints()
        .hit(super::failpoint::Point::RemoteCommandAfterExecReserve)
        .await?;
    let claimed = launch_claimed(daemon, request).await.map_err(|_| {
        Status::unavailable("the remote command launch task ended before its claim")
    })??;
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    if claimed {
        daemon
            .mesh()
            .failpoints()
            .hit(super::failpoint::Point::RemoteCommandAfterExecClaim)
            .await?;
    }
    #[cfg(not(any(test, feature = "mesh-test-hooks")))]
    let _ = claimed;
    Ok(receipt)
}

/// Claim and launch in one daemon-owned task, attached before the claim, so a dropped handler can't strand a claim.
fn launch_claimed(
    daemon: &Arc<DaemonCore>,
    request: v1::RunRemoteCommandRequest,
) -> tokio::sync::oneshot::Receiver<Result<bool, Status>> {
    let (claimed, outcome) = tokio::sync::oneshot::channel();
    let attached = attach(daemon, &request.dispatch_id);
    let daemon = daemon.clone();
    tokio::spawn(async move {
        let _attached = attached;
        let spec = match claim_exec(&daemon, &request).await {
            Ok(Some(spec)) => spec,
            other => {
                let _ = claimed.send(other.map(|_| false));
                return;
            }
        };
        let _ = claimed.send(Ok(true));
        let command_id = spec.command_id.clone();
        if let Err(status) = execute(&daemon, spec).await {
            tracing::warn!(%command_id, %status, "remote command did not complete");
        }
        forget(&command_id);
    });
    outcome
}

/// S7 identity records: `spawning`/`gated` need an admitting lane, `running` also G3 and its lease; `exited` is unconditional.
pub(crate) struct CommandLedger {
    daemon: Arc<DaemonCore>,
    command_id: String,
    dispatch_id: String,
}

impl CommandLedger {
    fn new(daemon: &Arc<DaemonCore>, command_id: &str, dispatch_id: &str) -> Self {
        Self {
            daemon: daemon.clone(),
            command_id: command_id.to_owned(),
            dispatch_id: dispatch_id.to_owned(),
        }
    }

    /// Writes `identity`; `Ok(None)` when the lane no longer admits it, else the lane's committed lease.
    async fn persist(&self, identity: &ProcIdentity) -> Result<Option<i64>, DaemonError> {
        let id = self.command_id.clone();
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
        write(&self.daemon, move |sql, _| {
            const RECORD: &str = "UPDATE remote_commands AS c SET sandbox_cgroup_path = ?2,
               sandbox_shim_pid = ?3, sandbox_start_identity = ?4, sandbox_boot_id = ?5,
               sandbox_proc_state = ?6, sandbox_exited_at_ms = ?7
             WHERE c.command_id = ?1";
            let updated = match state {
                ProcState::Exited => sql.execute(
                    RECORD,
                    params![id, row.0, row.1, row.2, row.3, row.4, row.5],
                )?,
                ProcState::Spawning | ProcState::Gated | ProcState::Running => {
                    let wnow = (state == ProcState::Running).then(|| clock.now_ms());
                    let admitted = format!(
                        "{RECORD} AND c.state = '{STATE_RUNNING}' AND {}",
                        lane_admits(" AND (?8 IS NULL OR w.lease_expires_at > ?8)")
                    );
                    sql.execute(
                        &admitted,
                        params![id, row.0, row.1, row.2, row.3, row.4, row.5, wnow],
                    )?
                }
            };
            if updated != 1 {
                return Ok(None);
            }
            sql.query_row(
                "SELECT w.lease_expires_at FROM remote_commands c
                 JOIN dispatch_worktrees w ON w.dispatch_id = c.dispatch_id WHERE c.command_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()
            .map(|lease| Some(lease.unwrap_or(i64::MAX)))
        })
        .await
        .map_err(|status| DaemonError::Containment(status.message().to_owned()))
    }

    fn closed(&self) -> DaemonError {
        DaemonError::Containment(format!(
            "command {} is no longer admitted: lane {} left running at its fence and slot",
            self.command_id, self.dispatch_id
        ))
    }
}

impl ProcLedger for CommandLedger {
    fn record<'a>(&'a self, identity: &'a ProcIdentity) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async move {
            match self.persist(identity).await? {
                Some(_) => Ok(()),
                None => Err(self.closed()),
            }
        })
    }

    /// Takes the dispatch's G3 lock, commits the conditional `running` record, and returns the permit holding it.
    fn release_gate<'a>(
        &'a self,
        running: &'a ProcIdentity,
    ) -> Io<'a, Result<GatePermit, DaemonError>> {
        Box::pin(async move {
            let gate = peer_lane::dispatch_gate(&self.daemon, &self.dispatch_id)
                .map_err(|status| DaemonError::Containment(status.message().to_owned()))?;
            let guard = gate.lock_owned().await;
            let lease = self.persist(running).await?.ok_or_else(|| self.closed())?;
            Ok(GatePermit {
                guard: Some(guard),
                lease_until_ms: Some(lease),
                written: Arc::default(),
            })
        })
    }
}

struct LogSink {
    daemon: Arc<DaemonCore>,
    command_id: String,
    ordinal: std::sync::atomic::AtomicU64,
    kept: std::sync::atomic::AtomicU64,
}

impl LogSink {
    async fn pump(&self, pipe: Option<impl tokio::io::AsyncRead + Unpin>, stream: &'static str) {
        use tokio::io::AsyncReadExt;
        let Some(mut pipe) = pipe else { return };
        let mut chunk = vec![0u8; LOG_CHUNK];
        loop {
            let read = match pipe.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(read) => read,
            };
            let kept = self
                .kept
                .fetch_add(read as u64, std::sync::atomic::Ordering::SeqCst);
            if kept >= MAX_LOG_BYTES {
                continue;
            }
            let ordinal = self
                .ordinal
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            let (id, body) = (self.command_id.clone(), chunk[..read].to_vec());
            let now = self.daemon.mesh().clock().now_ms();
            let appended = write(&self.daemon, move |sql, _| {
                sql.execute(
                    "INSERT INTO remote_command_logs (command_id, ordinal, stream, body, created_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![id, ordinal as i64, stream, body, now],
                )
            })
            .await;
            if appended.is_ok() {
                notify_appended(&self.command_id, ordinal);
            }
        }
    }
}

async fn settle(
    daemon: &DaemonCore,
    command_id: &str,
    state: &'static str,
    exit_code: Option<i32>,
) -> Result<usize, Status> {
    let id = command_id.to_owned();
    write(daemon, move |sql, cursor| {
        sql.execute(
            "UPDATE remote_commands SET state = ?2, exit_code = ?3, updated_cursor = ?4
             WHERE command_id = ?1 AND state = ?5",
            params![id, state, exit_code, cursor, STATE_RUNNING],
        )
    })
    .await
}

/// Runs the claimed spec in its dispatch's live slot; a refused sandbox is a proven non-exec.
async fn execute(
    daemon: &Arc<DaemonCore>,
    request: v1::RunRemoteCommandRequest,
) -> Result<(), Status> {
    match peer_lane::command_sandbox(daemon, &request.dispatch_id).await {
        Ok(sandbox) => {
            run_attached(
                daemon,
                &sandbox.host.launcher,
                sandbox.spec,
                &sandbox.limits,
                request,
            )
            .await
        }
        Err(status) => {
            settle(daemon, &request.command_id, STATE_FAILED, None).await?;
            Err(status)
        }
    }
}

/// B0 launch of one attached command; exit recorded only after the S7 proof, output past [`MAX_LOG_BYTES`] dropped.
pub(crate) async fn run_attached(
    daemon: &Arc<DaemonCore>,
    launcher: &LaneLauncher,
    sandbox: WorkerSandboxSpec,
    limits: &RunLimits,
    request: v1::RunRemoteCommandRequest,
) -> Result<(), Status> {
    let command_id = request.command_id.clone();
    let ledger = CommandLedger::new(daemon, &command_id, &request.dispatch_id);
    let mut argv = request.argv.into_iter().map(std::ffi::OsString::from);
    let program = argv.next().unwrap_or_default();
    let spawn = lane_process::contained(
        ContainmentPolicy::new(),
        sandbox,
        program,
        argv.collect(),
        SpawnIo {
            stdin: std::process::Stdio::null(),
            stdout: std::process::Stdio::piped(),
            stderr: std::process::Stdio::piped(),
        },
    );
    let mut launched = match launcher
        .launch(&ledger, &format!("cmd-{command_id}"), limits, spawn)
        .await
    {
        Ok(launched) => launched,
        Err(error) => {
            // B0 aborted before exec (or left its cgroup for drain/boot proof), so this never ran to completion.
            settle(daemon, &command_id, STATE_FAILED, None).await?;
            return Err(Status::from(error));
        }
    };
    let sink = LogSink {
        daemon: daemon.clone(),
        command_id: command_id.clone(),
        ordinal: std::sync::atomic::AtomicU64::new(0),
        kept: std::sync::atomic::AtomicU64::new(0),
    };
    let (stdout, stderr) = (launched.child.stdout.take(), launched.child.stderr.take());
    tokio::join!(sink.pump(stdout, "stdout"), sink.pump(stderr, "stderr"));
    let status = launched.child.wait().await;
    launcher
        .finish(&ledger, &mut launched.identity)
        .await
        .map_err(Status::from)?;
    let exit_code = status.ok().and_then(|status| status.code());
    settle(daemon, &command_id, STATE_EXITED, exit_code).await?;
    notify_appended(
        &command_id,
        sink.ordinal.load(std::sync::atomic::Ordering::SeqCst),
    );
    Ok(())
}

/// SQL: a recorded command run with no exit proof (`remote_commands_unproven_idx`, G4).
const UNPROVEN: &str = "sandbox_cgroup_path IS NOT NULL AND sandbox_exited_at_ms IS NULL";

/// A recorded command run whose exit is not yet proven.
fn unproven(
    sql: &Connection,
    dispatch_id: Option<&str>,
) -> rusqlite::Result<Vec<(String, String, ProcIdentity)>> {
    let mut statement = sql.prepare(&format!(
        "SELECT command_id, COALESCE(dispatch_id, ''), sandbox_cgroup_path, sandbox_shim_pid,
           sandbox_start_identity, COALESCE(sandbox_boot_id, ''), sandbox_proc_state
         FROM remote_commands
         WHERE {UNPROVEN} AND (?1 IS NULL OR dispatch_id = ?1)
         ORDER BY command_id"
    ))?;
    statement
        .query_map(params![dispatch_id], |row| {
            let state: Option<String> = row.get(6)?;
            Ok((
                row.get(0)?,
                row.get(1)?,
                ProcIdentity {
                    cgroup_path: PathBuf::from(row.get::<_, String>(2)?),
                    shim_pid: row.get(3)?,
                    start_identity: row.get(4)?,
                    boot_id: row.get(5)?,
                    state: state
                        .as_deref()
                        .and_then(ProcState::parse)
                        .unwrap_or(ProcState::Running),
                    exited_at_ms: None,
                },
            ))
        })?
        .collect()
}

/// `cgroup.kill` every attached run of `dispatch_id` that has a cgroup; one not created yet aborts at its gate.
async fn kill_attached(daemon: &DaemonCore, dispatch_id: &str) -> Result<(), DaemonError> {
    let id = dispatch_id.to_owned();
    let runs = daemon
        .query_ledger(move |sql| Ok(unproven(sql, Some(&id))?))
        .await
        .map_err(|status| DaemonError::Containment(status.message().to_owned()))?;
    for (_, _, identity) in runs {
        let cgroup = RunCgroup::at(&identity.cgroup_path)?;
        if let Err(error) = cgroup.kill()
            && cgroup.exists()
        {
            return Err(error);
        }
    }
    Ok(())
}

/// Removes the cgroup of every command of `dispatch_id` whose exit proof is recorded; a retry after a recovery that
/// stopped between its proof commit and the removal. `rmdir` never removes a populated cgroup.
async fn reap_proven(daemon: &DaemonCore, dispatch_id: &str) -> Result<(), DaemonError> {
    let id = dispatch_id.to_owned();
    let paths = daemon
        .query_ledger(move |sql| {
            Ok(sql
                .prepare(
                    "SELECT sandbox_cgroup_path FROM remote_commands
                     WHERE dispatch_id = ?1 AND sandbox_cgroup_path IS NOT NULL AND sandbox_exited_at_ms IS NOT NULL",
                )?
                .query_map(params![id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .map_err(|status| DaemonError::Containment(status.message().to_owned()))?;
    // Best effort: the recorded proof decides settlement. A path from an earlier delegation root is
    // not ours to touch, and a failed rmdir is retried by the next drain.
    for path in paths {
        let path = PathBuf::from(path);
        match RunCgroup::at(&path) {
            Ok(cgroup) => {
                if let Err(error) = cgroup.remove() {
                    tracing::warn!(%error, path = %path.display(), "proven command cgroup not removed");
                }
            }
            Err(_) => {
                tracing::debug!(path = %path.display(), "proven command cgroup is outside this root")
            }
        }
    }
    Ok(())
}

/// Proves every command attached to `dispatch_id` exited, killing them once `kill` flips; needs admission closed; returns the latest exit.
pub async fn drain_attached(
    daemon: &Arc<DaemonCore>,
    launcher: &LaneLauncher,
    dispatch_id: &str,
    mut kill: watch::Receiver<bool>,
) -> Result<Option<i64>, DaemonError> {
    let into_daemon = |status: Status| DaemonError::Containment(status.message().to_owned());
    let id = dispatch_id.to_owned();
    let lane = daemon
        .query_ledger(move |sql| Ok(lane_admission(sql, &id)?))
        .await
        .map_err(into_daemon)?;
    if peer_lane::lanes_ready(daemon)
        && lane
            .as_ref()
            .is_some_and(|(state, _)| state.as_str() == LANE_RUNNING)
    {
        return Err(DaemonError::Containment(format!(
            "cannot drain {dispatch_id}: its lane still admits commands"
        )));
    }
    let live = ATTACHED
        .lock()
        .get(&attached_key(daemon, dispatch_id))
        .map(watch::Sender::subscribe);
    let mut killed = false;
    if let Some(mut live) = live {
        loop {
            tokio::select! {
                _ = async { live.wait_for(|live| *live == 0).await.is_ok() } => break,
                flipped = async { kill.wait_for(|kill| *kill).await.is_ok() }, if !killed => {
                    killed = true;
                    if flipped {
                        kill_attached(daemon, dispatch_id).await?;
                    }
                }
            }
        }
    }
    let id = dispatch_id.to_owned();
    let leftovers = daemon
        .query_ledger(move |sql| Ok(unproven(sql, Some(&id))?))
        .await
        .map_err(into_daemon)?;
    for (command_id, dispatch_id, mut identity) in leftovers {
        let ledger = CommandLedger::new(daemon, &command_id, &dispatch_id);
        launcher.recover(&ledger, &mut identity, true).await?;
    }
    reap_proven(daemon, dispatch_id).await?;
    let id = dispatch_id.to_owned();
    let (latest, settled) = write(daemon, move |sql, cursor| {
        let settled = {
            let mut statement = sql.prepare(
                "SELECT command_id FROM remote_commands WHERE dispatch_id = ?1 AND state IN (?2, ?3)",
            )?;
            statement
                .query_map(params![id, STATE_EXEC_RESERVED, STATE_RUNNING], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        sql.execute(
            "UPDATE remote_commands
             SET state = CASE WHEN sandbox_exited_at_ms IS NULL THEN ?4 ELSE ?5 END, updated_cursor = ?6
             WHERE dispatch_id = ?1 AND state IN (?2, ?3)",
            params![id, STATE_EXEC_RESERVED, STATE_RUNNING, STATE_FAILED, STATE_EXITED, cursor],
        )?;
        let latest: Option<i64> = sql.query_row(
            "SELECT MAX(sandbox_exited_at_ms) FROM remote_commands WHERE dispatch_id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        Ok((latest, settled))
    })
    .await
    .map_err(into_daemon)?;
    settled.iter().for_each(|command_id| forget(command_id));
    Ok(latest)
}

/// The durable unproven marker: a recorded run of `dispatch_id` with no exit proof; its lane keeps its row and slot.
pub fn has_unproven(sql: &Connection, dispatch_id: &str) -> rusqlite::Result<bool> {
    sql.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM remote_commands WHERE dispatch_id = ?1 AND {UNPROVEN})"
        ),
        params![dispatch_id],
        |row| row.get(0),
    )
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandReconcile {
    /// Unfinished rows now `exec_uncertain`.
    pub uncertain: usize,
    /// Dispatches with a run whose recovery failed; each stays marked ([`has_unproven`]) for the next boot.
    pub unproven: Vec<String>,
}

/// Boot, before lane recovery: kill and prove every recorded run (legacy rows too), then mark unfinished rows
/// `exec_uncertain`. A failed proof quarantines only its lane: the row keeps `sandbox_exited_at_ms` NULL.
pub async fn boot_reconcile(daemon: &Arc<DaemonCore>) -> Result<CommandReconcile, Status> {
    let runs = daemon.query_ledger(|sql| Ok(unproven(sql, None)?)).await?;
    if !runs.is_empty() {
        let launcher = LaneLauncher::new(daemon.mesh()).map_err(Status::from)?;
        for (command_id, dispatch_id, mut identity) in runs {
            let ledger = CommandLedger::new(daemon, &command_id, &dispatch_id);
            if let Err(error) = launcher.recover(&ledger, &mut identity, true).await {
                tracing::error!(%command_id, %dispatch_id, %error, "remote command exit unproven at boot; lane quarantined");
            }
        }
    }
    write(daemon, |sql, _| {
        let uncertain = recover_uncertain(sql)?;
        let mut lanes: Vec<String> = unproven(sql, None)?
            .into_iter()
            .map(|(_, dispatch_id, _)| dispatch_id)
            .collect();
        lanes.sort();
        lanes.dedup();
        Ok(CommandReconcile {
            uncertain,
            unproven: lanes,
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio_stream::StreamExt;

    use super::*;
    use crate::daemon::DaemonConfig;
    use crate::mesh::clock::FakeBootClock;
    use crate::mesh::failpoint::Point;
    use crate::mesh::{ChannelBinding, Locality, MeshPeer, PeerPin, Transport};

    const ORIGIN: &str = "env-a";
    const OTHER: &str = "env-b";
    const T0: i64 = 1_700_000_000_000;
    const LANE_LEASE: i64 = T0 + 3_600_000;
    const SLOT: &str = "0:c";

    fn key(env: &str) -> u8 {
        if env == ORIGIN { 1 } else { 2 }
    }

    fn peer_ctx(env: &str) -> ConnCtx {
        ConnCtx {
            locality: Locality::Remote,
            transport: Transport::MeshNoise,
            binding: ChannelBinding::Noise([4; 32]),
            mesh_peer: Some(MeshPeer {
                env_id: env.to_owned(),
                noise_static: [key(env); 32],
            }),
            device_static: None,
        }
    }

    fn meta(daemon: &AkortDaemon, env: &str, request_id: String) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: request_id,
            device_id: format!("peer:{env}"),
            target: Some(v1::Target {
                environment_id: daemon.environment_id().to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    struct Fx {
        root: std::path::PathBuf,
        daemon: Arc<AkortDaemon>,
        clock: Arc<FakeBootClock>,
        lease: (String, u64),
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            self.daemon.shutdown();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Lanes ready; both origins pinned; `d1` runs on this peer for `env-a` at fence 3 in slot `0:c` and holds one lease.
    async fn fixture() -> Fx {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = std::path::PathBuf::from(format!("/tmp/akrc-{}", &id[id.len() - 8..]));
        let clock = Arc::new(FakeBootClock::new(T0));
        let daemon =
            AkortDaemon::open(DaemonConfig::new(root.join("state")).with_mesh_clock(clock.clone()))
                .expect("daemon");
        peer_lane::install(&daemon, peer_lane::PeerLanes::default_for(&daemon)).expect("lanes");
        peer_lane::boot_reconcile(&daemon)
            .await
            .expect("lanes ready");
        daemon
            .host(|tx| {
                for env in [ORIGIN, OTHER] {
                    let k = key(env);
                    let pin = PeerPin {
                        env_id: env.into(),
                        ed25519_pub: [k; 32],
                        noise_x25519_pub: [k; 32],
                        sealing_x25519_pub: [k; 32],
                        revoked: false,
                    };
                    crate::mesh::pin_peer(tx, &pin, 1)?;
                }
                tx.sql()
                    .execute(
                        "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id,
                           origin_env_id, lease_expires_at, state, last_contact_ms, owner_epoch, dispatch_fence, lane_id)
                         VALUES ('d1', 'repo1', 'trusted', ?2, ?1, ?3, 'running', 0, 1, 3, 'l1')",
                        params![ORIGIN, SLOT, LANE_LEASE],
                    )
                    .map_err(|_| issue(IssueCode::InvalidArgument))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        let lease = daemon
            .host(|tx| {
                let lease = v1::Lease {
                    r#ref: Some(tx.make_ref("leases", "lease-d1", 1)),
                    environment_id: tx.env.to_owned(),
                    resource_key: "build".into(),
                    slots: 1,
                    holder_id: "d1".into(),
                    fence: 1,
                    acquired_at: None,
                    revoking: false,
                    ..Default::default()
                };
                tx.put(lease);
                Ok(("lease-d1".to_owned(), 1))
            })
            .await
            .expect("host")
            .expect("lease");
        Fx {
            root,
            daemon,
            clock,
            lease,
        }
    }

    fn command(
        fx: &Fx,
        env: &str,
        command_id: &str,
        fence: u64,
    ) -> Request<v1::RunRemoteCommandRequest> {
        let mut request = Request::new(v1::RunRemoteCommandRequest {
            meta: meta(&fx.daemon, env, command_request_id(env, command_id)),
            command_id: command_id.into(),
            dispatch_id: "d1".into(),
            lane_id: "l1".into(),
            dispatch_fence: fence,
            lease_id: fx.lease.0.clone(),
            lease_fence: fx.lease.1,
            command_label: "build".into(),
            argv: vec!["/bin/true".into()],
        });
        request.extensions_mut().insert(peer_ctx(env));
        request
    }

    /// Reserves `command_id` and stops before the claim, as a crash right after `exec_reserved` would.
    async fn reserve_only(fx: &Fx, command_id: &str) -> v1::RunRemoteCommandRequest {
        fx.daemon
            .mesh()
            .failpoints()
            .crash(Point::RemoteCommandAfterExecReserve);
        let request = command(fx, ORIGIN, command_id, 3);
        let spec = request.get_ref().clone();
        assert!(
            run_remote_command(&fx.daemon, request).await.is_err(),
            "stopped after the reservation"
        );
        assert_eq!(
            state(fx, command_id).await.as_deref(),
            Some(STATE_EXEC_RESERVED)
        );
        spec
    }

    async fn claim(fx: &Fx, request: &v1::RunRemoteCommandRequest) -> Option<Vec<String>> {
        claim_exec(&fx.daemon, request)
            .await
            .expect("claim")
            .map(|spec| spec.argv)
    }

    fn ledger(fx: &Fx, command_id: &str) -> CommandLedger {
        CommandLedger::new(&fx.daemon, command_id, "d1")
    }

    fn outbound(
        fx: &Fx,
        authorized: ReadAuthorized,
        queued: tokio::sync::mpsc::Receiver<Result<v1::LogChunk, Status>>,
    ) -> LogStream {
        let authz = fx.daemon.mesh().subscribe_authz(&authorized.device_id);
        emit(fx.daemon.core().clone(), authorized, authz, queued)
    }

    async fn rows(fx: &Fx) -> i64 {
        fx.daemon
            .query_ledger(|sql| {
                Ok(sql.query_row("SELECT COUNT(*) FROM remote_commands", [], |r| r.get(0))?)
            })
            .await
            .expect("count")
    }

    async fn state(fx: &Fx, command_id: &str) -> Option<String> {
        let id = command_id.to_owned();
        fx.daemon
            .query_ledger(move |sql| {
                Ok(sql
                    .query_row(
                        "SELECT state FROM remote_commands WHERE command_id = ?1",
                        params![id],
                        |r| r.get(0),
                    )
                    .optional()?)
            })
            .await
            .expect("state")
    }

    async fn set_lane(fx: &Fx, lane_state: &'static str) {
        fx.daemon
            .host(move |tx| {
                tx.sql()
                    .execute(
                        "UPDATE dispatch_worktrees SET state = ?1 WHERE dispatch_id = 'd1'",
                        params![lane_state],
                    )
                    .map_err(|_| issue(IssueCode::InvalidArgument))
            })
            .await
            .expect("host")
            .expect("lane state");
    }

    fn is_rejected(receipt: &v1::Receipt, code: IssueCode) -> bool {
        receipt.phase == Some(v1::ReceiptPhase::Rejected as i32)
            && receipt.issue.as_ref().and_then(|issue| issue.code) == Some(code as i32)
    }

    fn identity(state: ProcState) -> ProcIdentity {
        ProcIdentity {
            cgroup_path: PathBuf::from("/sys/fs/cgroup/akortd-runs/run-cmd-c1"),
            shim_pid: None,
            start_identity: None,
            boot_id: "fake-boot-0".into(),
            state,
            exited_at_ms: None,
        }
    }

    #[test]
    fn request_ids_are_stable_v7_shaped_and_bound_to_origin_and_command() {
        let id = command_request_id(ORIGIN, "c1");
        assert_eq!(id, command_request_id(ORIGIN, "c1"));
        assert_ne!(id, command_request_id(OTHER, "c1"));
        assert_ne!(id, command_request_id(ORIGIN, "c2"));
        assert!(akort_proto::parse_request_id("id", &id).is_ok(), "{id}");
    }

    #[test]
    fn the_log_request_hash_ignores_only_the_proof() {
        let request = v1::RemoteCommandLogRequest {
            command_id: "c1".into(),
            owner_epoch: 1,
            dispatch_fence: 3,
            after_ordinal: 7,
            read_proof: None,
        };
        let proved = v1::RemoteCommandLogRequest {
            read_proof: Some(v1::DeviceReadProof::default()),
            ..request.clone()
        };
        assert_eq!(logs_request_sha256(&request), logs_request_sha256(&proved));
        let moved = v1::RemoteCommandLogRequest {
            after_ordinal: 8,
            ..request.clone()
        };
        assert_ne!(logs_request_sha256(&request), logs_request_sha256(&moved));
    }

    #[tokio::test]
    async fn the_route_refuses_wrong_peer_stale_fence_revoked_pin_and_foreign_request_ids() {
        let fx = fixture().await;
        let code = |result: Result<v1::Receipt, Status>| result.map(|_| ()).map_err(|s| s.code());
        assert_eq!(
            code(run_remote_command(&fx.daemon, command(&fx, OTHER, "c1", 3)).await),
            Err(tonic::Code::PermissionDenied),
            "a pinned peer that is not the dispatch's origin"
        );
        assert_eq!(
            code(run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 2)).await),
            Err(tonic::Code::PermissionDenied),
            "a stale dispatch fence"
        );
        let mut forged = command(&fx, ORIGIN, "c1", 3);
        forged.get_mut().meta = meta(&fx.daemon, ORIGIN, akort_proto::new_request_id());
        assert_eq!(
            code(run_remote_command(&fx.daemon, forged).await),
            Err(tonic::Code::InvalidArgument),
            "a request id not derived from the command id"
        );
        fx.daemon
            .host(|tx| crate::mesh::revoke_peer_pin(tx, ORIGIN))
            .await
            .expect("host")
            .expect("revoke");
        assert!(
            run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 3))
                .await
                .is_err(),
            "a revoked pin"
        );
        assert_eq!(rows(&fx).await, 0, "no refusal reserved anything");
    }

    #[tokio::test]
    async fn a_retry_replays_its_receipt_and_never_reserves_twice() {
        let fx = fixture().await;
        let first = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 3))
            .await
            .expect("reserved");
        let again = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 3))
            .await
            .expect("replayed");
        assert_eq!(first.result, again.result);
        assert_eq!(rows(&fx).await, 1);
    }

    #[tokio::test]
    async fn a_conflicting_request_for_a_reserved_command_never_execs_its_argv() {
        let fx = fixture().await;
        let reserved = reserve_only(&fx, "c1").await;
        let mut conflicting = command(&fx, ORIGIN, "c1", 3);
        conflicting.get_mut().argv = vec!["/bin/sh".into(), "-c".into(), "exit 9".into()];
        let forged = conflicting.get_ref().clone();
        let refused = run_remote_command(&fx.daemon, conflicting)
            .await
            .expect("the replayed refusal");
        assert!(is_rejected(&refused, IssueCode::IdempotencyConflict));
        assert_eq!(
            state(&fx, "c1").await.as_deref(),
            Some(STATE_EXEC_RESERVED),
            "a refused request never reaches the claim"
        );
        assert_eq!(
            claim(&fx, &forged).await,
            None,
            "only the reserved digest claims"
        );
        assert_eq!(
            claim(&fx, &reserved).await,
            Some(reserved.argv.clone()),
            "the claim execs the persisted spec"
        );
    }

    #[tokio::test]
    async fn a_replayed_receipt_after_lease_release_never_execs() {
        let fx = fixture().await;
        let reserved = reserve_only(&fx, "c1").await;
        fx.daemon
            .host(|tx| {
                tx.remove::<v1::Lease>("lease-d1");
                Ok(())
            })
            .await
            .expect("host")
            .expect("release");
        let replayed = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 3))
            .await
            .expect("the receipt replays");
        assert_eq!(replayed.phase, Some(v1::ReceiptPhase::Accepted as i32));
        assert_eq!(
            state(&fx, "c1").await.as_deref(),
            Some(STATE_EXEC_RESERVED),
            "a replay after the lease is released never claims"
        );
        assert_eq!(claim(&fx, &reserved).await, None);
    }

    #[tokio::test]
    async fn a_handler_dropped_after_the_claim_commits_never_strands_the_run() {
        let fx = fixture().await;
        let points = fx.daemon.mesh().failpoints();
        let barrier = points.barrier(Point::RemoteCommandAfterExecClaim);
        let handler = {
            let daemon = fx.daemon.clone();
            let request = command(&fx, ORIGIN, "c1", 3);
            tokio::spawn(async move { run_remote_command(&daemon, request).await })
        };
        barrier.reached().await;
        let live = ATTACHED
            .lock()
            .get(&attached_key(&fx.daemon, "d1"))
            .map(watch::Sender::subscribe);
        handler.abort();
        assert!(handler.await.expect_err("dropped").is_cancelled());
        points.clear(Point::RemoteCommandAfterExecClaim);
        barrier.release();
        if let Some(mut live) = live {
            live.wait_for(|live| *live == 0).await.ok();
        }
        assert_eq!(
            state(&fx, "c1").await.as_deref(),
            Some(STATE_FAILED),
            "the daemon-owned launch settled the claimed run (no lane host here, so a proven non-exec)"
        );
        let replayed = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c1", 3))
            .await
            .expect("the receipt replays");
        assert_eq!(replayed.phase, Some(v1::ReceiptPhase::Accepted as i32));
        assert_eq!(state(&fx, "c1").await.as_deref(), Some(STATE_FAILED));
        assert_eq!(rows(&fx).await, 1);
    }

    #[tokio::test]
    async fn a_command_cannot_spawn_after_the_lane_leaves_running() {
        let fx = fixture().await;
        let claimed = reserve_only(&fx, "c1").await;
        let waiting = reserve_only(&fx, "c3").await;
        assert!(claim(&fx, &claimed).await.is_some());
        set_lane(&fx, "returning").await;

        assert_eq!(
            claim(&fx, &waiting).await,
            None,
            "admission closed for the claim"
        );
        assert!(
            ledger(&fx, "c1")
                .record(&identity(ProcState::Spawning))
                .await
                .is_err(),
            "a claimed run cannot record a process once its lane left running"
        );
        let recorded: Option<String> = fx
            .daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT sandbox_cgroup_path FROM remote_commands WHERE command_id = 'c1'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await
            .expect("row");
        assert_eq!(recorded, None, "no cgroup is ever created for it");
        let refused = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c2", 3))
            .await
            .expect("receipt");
        assert!(is_rejected(&refused, IssueCode::GateBlocked));
        assert_eq!(state(&fx, "c2").await, None, "nothing new is reserved");
    }

    #[tokio::test]
    async fn the_gate_record_holds_g3_and_refuses_a_lapsed_lane_lease() {
        let fx = fixture().await;
        let request = reserve_only(&fx, "c1").await;
        assert!(claim(&fx, &request).await.is_some());
        let ledger = ledger(&fx, "c1");
        ledger
            .record(&identity(ProcState::Spawning))
            .await
            .expect("spawning");
        ledger
            .record(&identity(ProcState::Gated))
            .await
            .expect("gated");
        let gate = peer_lane::dispatch_gate(&fx.daemon, "d1").expect("gate");
        let permit = ledger
            .release_gate(&identity(ProcState::Running))
            .await
            .expect("permit");
        assert_eq!(permit.lease_until_ms, Some(LANE_LEASE));
        assert!(gate.try_lock().is_err(), "the permit holds G3");
        drop(permit);
        assert!(gate.try_lock().is_ok());

        fx.clock.advance(Duration::from_secs(3_600));
        assert!(
            ledger
                .release_gate(&identity(ProcState::Running))
                .await
                .is_err(),
            "the gate record needs an unexpired lane lease"
        );
        ledger
            .record(&ProcIdentity {
                exited_at_ms: Some(T0),
                ..identity(ProcState::Exited)
            })
            .await
            .expect("the exit record is unconditional");
    }

    #[tokio::test]
    async fn reserve_exec_refuses_past_the_attached_cap() {
        let fx = fixture().await;
        fx.daemon
            .host(|tx| {
                for n in 0..=MAX_ATTACHED_COMMANDS {
                    let state = match n {
                        0 => STATE_EXITED,
                        n if n % 2 == 0 => STATE_RUNNING,
                        _ => STATE_EXEC_RESERVED,
                    };
                    tx.sql()
                        .execute(
                            "INSERT INTO remote_commands (command_id, mission_id, lane_id, peer_env_id, owner_epoch,
                               dispatch_fence, lease_id, lease_fence, state, updated_cursor, dispatch_id, slot_claim)
                             VALUES (?1, '', 'l1', ?2, 1, 3, 'lease-d1', 1, ?3, 0, 'd1', ?4)",
                            params![format!("seed-{n}"), ORIGIN, state, SLOT],
                        )
                        .map_err(|_| issue(IssueCode::InvalidArgument))?;
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        let refused = run_remote_command(&fx.daemon, command(&fx, ORIGIN, "c-over", 3))
            .await
            .expect("receipt");
        assert!(is_rejected(&refused, IssueCode::GateBlocked));
        assert_eq!(
            refused.issue.as_ref().map(|issue| issue.blocker_count),
            Some(Some(MAX_ATTACHED_COMMANDS as u64))
        );
        assert_eq!(state(&fx, "c-over").await, None);

        fx.daemon
            .host(|tx| {
                tx.sql()
                    .execute(
                        "UPDATE remote_commands SET state = 'exited' WHERE command_id = 'seed-1'",
                        [],
                    )
                    .map_err(|_| issue(IssueCode::InvalidArgument))
            })
            .await
            .expect("host")
            .expect("finish one");
        reserve_only(&fx, "c-next").await;
    }

    #[tokio::test]
    async fn reopen_marks_unproven_runs_uncertain_and_never_reruns_them() {
        let fx = fixture().await;
        fx.daemon
            .host(|tx| {
                for (id, state) in [("c1", STATE_EXEC_RESERVED), ("c2", STATE_RUNNING), ("c3", STATE_EXITED)] {
                    tx.sql()
                        .execute(
                            "INSERT INTO remote_commands (command_id, mission_id, lane_id, peer_env_id, owner_epoch,
                               dispatch_fence, lease_id, lease_fence, state, updated_cursor, sandbox_exited_at_ms)
                             VALUES (?1, '', 'l1', 'env-a', 1, 3, 'x', 1, ?2, 0, CASE WHEN ?2 = 'exited' THEN 1 END)",
                            params![id, state],
                        )
                        .map_err(|_| issue(IssueCode::InvalidArgument))?;
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        assert_eq!(
            boot_reconcile(&fx.daemon).await.expect("reconcile"),
            CommandReconcile {
                uncertain: 2,
                unproven: Vec::new()
            }
        );
        let states: Vec<String> = fx
            .daemon
            .query_ledger(|sql| {
                let mut st =
                    sql.prepare("SELECT state FROM remote_commands ORDER BY command_id")?;
                Ok(st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)
            })
            .await
            .expect("states");
        assert_eq!(
            states,
            [STATE_EXEC_UNCERTAIN, STATE_EXEC_UNCERTAIN, STATE_EXITED]
        );
        let replay = v1::RunRemoteCommandRequest {
            command_id: "c1".into(),
            ..Default::default()
        };
        assert_eq!(claim(&fx, &replay).await, None, "uncertain never execs");
    }

    fn grant(fx: &Fx, ttl_ms: u64) -> ReadAuthorized {
        ReadAuthorized {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            destination_env_id: fx.daemon.environment_id().to_owned(),
            interest_scope_digest: [0; 32],
            expires_at_ms: T0 as u64 + ttl_ms,
            authz_epoch: fx.daemon.mesh().authz_epoch("phone"),
        }
    }

    fn chunk(ordinal: u64) -> v1::LogChunk {
        v1::LogChunk {
            process_id: "c1".into(),
            ordinal,
            data: b"line".to_vec(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_chunk_queued_before_expiry_is_dropped_at_emission() {
        let fx = fixture().await;
        let (queue, queued) = tokio::sync::mpsc::channel(LOG_PAGE);
        let mut stream = outbound(&fx, grant(&fx, 10_000), queued);
        for ordinal in [1, 2] {
            queue.send(Ok(chunk(ordinal))).await.expect("queued");
        }
        let first = stream.next().await.expect("frame").expect("authorized");
        assert_eq!(first.ordinal, 1);
        fx.clock.advance(Duration::from_secs(10));
        let ended = stream
            .next()
            .await
            .expect("item")
            .expect_err("expired at emission");
        assert_eq!(ended.code(), tonic::Code::PermissionDenied);
        assert!(
            stream.next().await.is_none(),
            "frame 2, queued before expiry, is never emitted"
        );
    }

    #[tokio::test]
    async fn revocation_mid_stream_drops_queued_chunks() {
        let fx = fixture().await;
        let (queue, queued) = tokio::sync::mpsc::channel(LOG_PAGE);
        let mut stream = outbound(&fx, grant(&fx, 600_000), queued);
        for ordinal in [1, 2, 3] {
            queue.send(Ok(chunk(ordinal))).await.expect("queued");
        }
        let first = stream.next().await.expect("frame").expect("authorized");
        assert_eq!(first.ordinal, 1);
        fx.daemon.mesh().bump_authz_epoch("phone");
        let ended = stream
            .next()
            .await
            .expect("item")
            .expect_err("revoked mid-stream");
        assert_eq!(ended.code(), tonic::Code::PermissionDenied);
        assert!(
            stream.next().await.is_none(),
            "frames 2 and 3, queued before the revoke, are dropped"
        );
    }

    #[cfg(target_os = "linux")]
    mod contained {
        use super::*;
        use crate::containment::ensure_agent_socket_dir;
        use crate::daemon::SESSION_TOKEN_FILE;

        const LIMITS: RunLimits = RunLimits {
            memory_bytes: 256 * 1024 * 1024,
            pids: 64,
            cpu_millicores: 1000,
            fsize_bytes: None,
            nofile: Some(256),
        };

        /// A claimed `c` on `d1`, launched through B0 the way `run_remote_command` does after its claim.
        async fn launch_attached(
            fx: &Fx,
            launcher: &LaneLauncher,
            command_id: &str,
            script: &str,
        ) -> tokio::task::JoinHandle<Result<(), Status>> {
            let id = command_id.to_owned();
            fx.daemon
                .host(move |tx| {
                    tx.sql()
                        .execute(
                            "INSERT INTO remote_commands (command_id, mission_id, lane_id, peer_env_id, owner_epoch,
                               dispatch_fence, lease_id, lease_fence, state, updated_cursor, dispatch_id, slot_claim)
                             VALUES (?1, '', 'l1', ?2, 1, 3, 'lease-d1', 1, 'running', 0, 'd1', ?3)",
                            params![id, ORIGIN, SLOT],
                        )
                        .map_err(|_| issue(IssueCode::InvalidArgument))
                })
                .await
                .expect("host")
                .expect("claimed row");
            let (state_dir, worktree) = (fx.root.join("state"), fx.root.join("worktree"));
            std::fs::create_dir_all(&worktree).expect("worktree");
            if !state_dir.join(SESSION_TOKEN_FILE).exists() {
                std::fs::write(state_dir.join(SESSION_TOKEN_FILE), "secret").expect("token");
            }
            let sock_dir = ensure_agent_socket_dir(&state_dir, "cmd-t").expect("sock dir");
            let sandbox = WorkerSandboxSpec::new("cmd-t", &worktree, &sock_dir);
            let request = v1::RunRemoteCommandRequest {
                command_id: command_id.into(),
                dispatch_id: "d1".into(),
                argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
                ..Default::default()
            };
            let attached = attach(&fx.daemon, "d1");
            let (daemon, launcher) = (fx.daemon.clone(), launcher.clone());
            tokio::spawn(async move {
                let _attached = attached;
                run_attached(&daemon, &launcher, sandbox, &LIMITS, request).await
            })
        }

        async fn proof(fx: &Fx, command_id: &str) -> (String, Option<String>, Option<i64>, i64) {
            let id = command_id.to_owned();
            fx.daemon
                .query_ledger(move |sql| {
                    Ok(sql.query_row(
                        "SELECT state, sandbox_proc_state, sandbox_exited_at_ms,
                           (SELECT COUNT(*) FROM remote_command_logs l WHERE l.command_id = c.command_id)
                         FROM remote_commands c WHERE command_id = ?1",
                        params![id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )?)
                })
                .await
                .expect("row")
        }

        async fn cgroup_of(fx: &Fx, command_id: &str) -> RunCgroup {
            let id = command_id.to_owned();
            let path: String = fx
                .daemon
                .query_ledger(move |sql| {
                    Ok(sql.query_row(
                        "SELECT sandbox_cgroup_path FROM remote_commands WHERE command_id = ?1",
                        params![id],
                        |r| r.get(0),
                    )?)
                })
                .await
                .expect("cgroup path");
            RunCgroup::at(std::path::Path::new(&path)).expect("run cgroup")
        }

        async fn yield_a_while() {
            for _ in 0..64 {
                tokio::task::yield_now().await;
            }
        }

        #[tokio::test]
        #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner (see lane_process.rs)"]
        async fn drain_joins_a_launcher_between_spawning_and_gate() {
            let fx = fixture().await;
            let launcher = lane_process::test_launcher(fx.daemon.mesh(), crate::SHIM_ENTRY);
            let barrier = fx
                .daemon
                .mesh()
                .failpoints()
                .barrier(Point::LaneProcessAfterSpawnBeforeGate);
            let mut run =
                launch_attached(&fx, &launcher, "c-join", "echo ran; exec sleep 600").await;
            tokio::select! {
                () = barrier.reached() => {}
                ended = &mut run => panic!("the launch ended before its gate: {ended:?}"),
            }
            set_lane(&fx, "cancel_requested").await;

            let (kill, kill_rx) = watch::channel(false);
            let drain = {
                let (daemon, launcher) = (fx.daemon.clone(), launcher.clone());
                tokio::spawn(async move { drain_attached(&daemon, &launcher, "d1", kill_rx).await })
            };
            yield_a_while().await;
            assert!(
                !drain.is_finished(),
                "a launcher parked before its gate byte is joined, not skipped"
            );
            kill.send_replace(true);
            cgroup_of(&fx, "c-join")
                .await
                .exited()
                .await
                .expect("the kill reached the parked shim");
            assert!(!drain.is_finished(), "the launcher has not joined yet");
            barrier.release();

            let latest = drain.await.expect("join").expect("drained");
            assert!(run.await.expect("join").is_err(), "the launch aborted");
            let (state, proc_state, exited_at, logs) = proof(&fx, "c-join").await;
            assert_eq!(state, STATE_FAILED);
            assert_eq!(proc_state.as_deref(), Some("exited"));
            assert_eq!((exited_at, latest), (Some(T0), Some(T0)));
            assert_eq!(logs, 0, "the command never ran");
        }

        async fn exit_record(fx: &Fx, command_id: &str) -> (String, Option<i64>) {
            let id = command_id.to_owned();
            fx.daemon
                .query_ledger(move |sql| {
                    Ok(sql.query_row(
                        "SELECT state, sandbox_exited_at_ms FROM remote_commands WHERE command_id = ?1",
                        params![id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?)
                })
                .await
                .expect("row")
        }

        #[tokio::test]
        #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner (see lane_process.rs)"]
        async fn a_failed_boot_recovery_leaves_the_row_unproven_until_a_later_proof() {
            let fx = fixture().await;
            let runs = lane_process::CgroupRoot::ensure()
                .expect("delegated cgroup v2")
                .runs
                .clone();
            let id = uuid::Uuid::now_v7().simple().to_string();
            let gone = runs.join(format!("run-cmd-lost-{id}"));
            let path = gone.to_string_lossy().into_owned();
            fx.daemon
                .host(move |tx| {
                    tx.sql()
                        .execute(
                            "INSERT INTO remote_commands (command_id, mission_id, lane_id, peer_env_id, owner_epoch,
                               dispatch_fence, lease_id, lease_fence, state, updated_cursor, dispatch_id, slot_claim,
                               sandbox_cgroup_path, sandbox_boot_id, sandbox_proc_state)
                             VALUES ('c-lost', '', 'l1', ?1, 1, 3, 'lease-d1', 1, 'running', 0, 'd1', ?2, ?3,
                               'fake-boot-0', 'running')",
                            params![ORIGIN, SLOT, path],
                        )
                        .map_err(|_| issue(IssueCode::InvalidArgument))
                })
                .await
                .expect("host")
                .expect("a running row whose cgroup vanished in this boot");

            let report = boot_reconcile(&fx.daemon)
                .await
                .expect("an unproven command quarantines its lane, not the daemon");
            assert_eq!(report.unproven, ["d1"], "never all-clear: {report:?}");
            assert_eq!(
                exit_record(&fx, "c-lost").await,
                (STATE_EXEC_UNCERTAIN.to_owned(), None),
                "the failed recovery leaves no exit proof in the row"
            );
            let marked = fx
                .daemon
                .query_ledger(|sql| Ok(has_unproven(sql, "d1")?))
                .await
                .expect("marker");
            assert!(marked, "peer boot sees the lane's unproven command");
            let replay = v1::RunRemoteCommandRequest {
                command_id: "c-lost".into(),
                ..Default::default()
            };
            assert_eq!(claim(&fx, &replay).await, None, "never re-executed");

            fx.clock.reboot("fake-boot-1");
            let report = boot_reconcile(&fx.daemon).await.expect("reconcile");
            assert!(report.unproven.is_empty(), "{report:?}");
            let (state, exited_at) = exit_record(&fx, "c-lost").await;
            assert_eq!(state, STATE_EXEC_UNCERTAIN);
            assert!(exited_at.is_some(), "the reboot proves the exit");
            let marked = fx
                .daemon
                .query_ledger(|sql| Ok(has_unproven(sql, "d1")?))
                .await
                .expect("marker");
            assert!(!marked, "the proof clears the lane");
        }

        #[tokio::test]
        #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner (see lane_process.rs)"]
        async fn a_natural_drain_escalates_to_kill_on_cancel() {
            let fx = fixture().await;
            let launcher = lane_process::test_launcher(fx.daemon.mesh(), crate::SHIM_ENTRY);
            let mut appended = appends("c-drain");
            let mut run =
                launch_attached(&fx, &launcher, "c-drain", "echo up; exec sleep 600").await;
            tokio::select! {
                up = appended.wait_for(|ordinal| *ordinal >= 1) => {
                    up.expect("the command is running");
                }
                ended = &mut run => panic!("the command ended before running: {ended:?}"),
            }
            set_lane(&fx, "returning").await;

            let (kill, kill_rx) = watch::channel(false);
            let drain = {
                let (daemon, launcher) = (fx.daemon.clone(), launcher.clone());
                tokio::spawn(async move { drain_attached(&daemon, &launcher, "d1", kill_rx).await })
            };
            yield_a_while().await;
            assert!(
                !drain.is_finished(),
                "a natural drain waits for the running command"
            );
            let cgroup = cgroup_of(&fx, "c-drain").await;
            assert!(cgroup.populated().expect("events"));

            kill.send_replace(true);
            let latest = drain.await.expect("join").expect("drained");
            run.await
                .expect("join")
                .expect("the run settled with its exit proof");
            let (state, proc_state, exited_at, logs) = proof(&fx, "c-drain").await;
            assert_eq!(state, STATE_EXITED);
            assert_eq!(proc_state.as_deref(), Some("exited"));
            assert_eq!(exited_at, latest);
            assert!(latest.is_some());
            assert!(logs >= 1);
            assert!(!cgroup.exists(), "removed only after the exit proof");
            forget("c-drain");
        }
    }
}
