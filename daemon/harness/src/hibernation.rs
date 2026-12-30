//! Fenced LRU RAM-watermark hibernation, resume reservation and boot reconciliation.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use akort_proto::v1;
use sha2::Digest;
use tokio::sync::{Notify, watch};

use super::memory::{MemoryError, MemorySampler};
use super::pool::{
    CancelOutcome, LaunchContract, LaunchSpec, PoolError, Prepared, ReattachRefused, Reattached,
    RuntimeAdapter, RuntimeClass, RuntimeTable, SessionBinding, SessionKey, SessionLaunch,
    TerminateOutcome, TurnAttempt, terminate_verified,
};
use super::session_store::{
    self as store, Busy, DispatchCheck, HandleState, LaunchMarker, ResumeFence, SessionHandle,
    StoreError, TurnFence,
};
use super::settle::TurnLedger;
use super::workspace::LaunchSpecSource;
use crate::clock::Clock;
use crate::containment::{ENV_AGENT_TOKEN, JoinOutcome, ScopeJoin};
use crate::daemon::AkortDaemon;
use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec, MintedAgentToken};
use crate::mission::RestartProgress;
use crate::process::cgroup::{self, ScopeFs, Undelegated};
use crate::process::{Liveness, ProcessHost};
use crate::state::{ActiveAttempt, AttemptKind, AttemptPhase};

mod launch_failure;
mod owner_retirement;

pub use launch_failure::LAUNCH_RETRY_WINDOW;
use launch_failure::{classify, hold_and_report, report_hold, shown};

pub const CHECKPOINT_DIR: &str = "harness-checkpoints";
/// Sampling cadence while non-multiplexed warm sessions exist.
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
const CHECKPOINT_HASH_TAG: &str = "#sha256:";
const EXIT_POLL: Duration = Duration::from_millis(50);
/// How long graceful shutdown lets in-flight resumes settle before fencing them.
pub const RESUME_DRAIN: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HibernationError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Memory(#[from] MemoryError),
    #[error("no runtime adapter registered for harness {0}")]
    UnknownHarness(String),
    #[error("checkpoint: {0}")]
    Checkpoint(String),
    #[error("session process did not exit after SIGTERM")]
    ExitTimeout,
    #[error("no recorded process identity proves the session exited")]
    ExitUnconfirmed,
    #[error("dispatch admission is closed for shutdown")]
    ShuttingDown,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HibernatorConfig {
    pub high_pct: f64,
    pub low_pct: f64,
    pub idle_hibernate_ms: i64,
    pub exit_timeout: Duration,
}

impl HibernatorConfig {
    pub fn from_daemon(daemon: &AkortDaemon) -> Self {
        Self {
            high_pct: f64::from(daemon.ram_high_watermark_pct()),
            low_pct: f64::from(daemon.ram_low_watermark_pct()),
            idle_hibernate_ms: i64::try_from(daemon.idle_hibernate_secs())
                .unwrap_or(i64::MAX / 1000)
                .saturating_mul(1000),
            exit_timeout: Duration::from_secs(10),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Pressure,
    Idle,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TickReport {
    /// `None` when the memory sampler failed; only idle eviction ran.
    pub used_pct: Option<f64>,
    pub pressure: bool,
    pub hibernated: Vec<(SessionKey, Trigger)>,
    pub skipped: Vec<(SessionKey, HibernationError)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeOutcome {
    Resumed {
        launch: SessionLaunch,
        session_gen: i64,
    },
    AlreadyWarm,
    NotWakeable(HandleState),
    /// Stop, Pause or a revoking lease forbids relaunching; the handle stays `hibernated`.
    Fenced(ResumeFence),
    /// The turn, pin or live session moved before spawning; the handle stays `hibernated`.
    Superseded(DispatchBlock),
}

impl WakeOutcome {
    fn blocked(block: DispatchBlock) -> Self {
        match block {
            DispatchBlock::Stopped => Self::Fenced(ResumeFence::Stopped),
            DispatchBlock::Paused => Self::Fenced(ResumeFence::Paused),
            DispatchBlock::AdmissionFenced => Self::Fenced(ResumeFence::Revoking),
            other => Self::Superseded(other),
        }
    }
}

/// Why `ready_launch` prepared nothing.
enum Unready {
    Fenced(ResumeFence),
    Failed(HibernationError),
}

/// Who a cold wake reserves for: the current turn, or a restart's `origin` under its held claim.
enum Waking {
    Wake,
    Relaunch {
        claim: store::OutboxClaim,
        origin: TurnFence,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciled {
    Hibernated,
    /// An unstarted `pre_spawn` reservation went back to `hibernated`; dispatch wakes it after boot.
    LaunchReverted,
    RecoveryHold,
    /// A `recovery_hold` whose exit, claims and checkpoint are now proven went back to `hibernated`.
    Released,
    /// Exit and claims proven but the checkpoint is missing or corrupt: `hibernated` with a transcript HandoffPacket.
    ReleasedViaHandoff,
    /// An Owner-recovered `recovery_hold` whose runtime was proven gone: `hibernated` with its native context discarded, so the next turn launches fresh.
    ReleasedCold,
    /// A first launch that never reached `spawning` went back to `closed`; dispatch relaunches it.
    FreshLaunchReverted,
    /// A warm shared-host session the restarted daemon reconnected to and verified against the live host.
    WarmReattached,
    /// A warm subprocess session whose process provably exited with akortd: `hibernated`, natively resumable.
    WarmReleased,
    /// A warm in-process session lost with akortd: `hibernated` with a transcript handoff the next turn replays.
    WarmReleasedViaHandoff,
    /// A restart's source proven not running and its restart still current: `hibernated` without its native session.
    Retired,
    /// A `retire:` row whose restart went stale: proven not running and `hibernated` keeping its native session.
    RetireAbandoned,
    /// An acknowledged seed turn on a reattached shared-host session whose terminal tracking resumed.
    SeedTracked,
    /// An acknowledged non-seed turn on a reattached live session whose terminal tracking resumed.
    AttemptTracked,
    /// An acknowledged seed turn whose runtime provably ended with akortd: the turn settled as interrupted.
    SeedSettledInterrupted,
}

enum TrackAttempt {
    Tracked,
    Hold,
    Refused(ReattachRefused),
}

/// Who drives a `recovery_hold` pass; only the Owner's request for exactly `hold_id` may signal or terminate a runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldPass {
    Boot,
    ExitProven,
    OwnerRequested { hold_id: u64 },
}

/// What a liveness proof may do: read only, or (the Owner's claimed request alone) signal, terminate or unbind first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Authority {
    /// `fresh_boot`: the daemon that owned any in-process runtime is gone, the one inference boot may make.
    ReadOnly {
        fresh_boot: bool,
    },
    Owner(OwnerClaim),
}

/// The Owner's request for hold `hold_id`, claimed at `epoch` on the row at `fence`; re-read before each irreversible act.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OwnerClaim {
    hold_id: u64,
    epoch: u64,
    fence: store::Fence,
    process_exit_proven: bool,
    idle_boot_gone: bool,
    gen_matches_attempt: bool,
    binding_matches_attempt: bool,
}

/// The one answer to "is this session's runtime gone", derived per runtime class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeLiveness {
    Gone,
    Live,
    Unknown,
}

/// What `Hibernator::retire` needs from the restart plan: the held claim, the restart's `origin` fence and the source row it matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetirePlan {
    pub claim: store::OutboxClaim,
    pub origin: TurnFence,
    pub source: store::Fence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetireOutcome {
    /// `hibernated` with no native session, and `Retired` stamped on the claim.
    Retired(Box<SessionHandle>),
    /// A fence or the claim moved before anything was stopped; the source is untouched.
    Fenced(DispatchBlock),
    /// Not-running could not be proven; the source holds its `retire:` marker for boot.
    RecoveryHold,
}

/// A retire transition's refusal as an outcome; only errors that wrote nothing are mapped (the store checks fences before writing).
fn fenced(result: Result<SessionHandle, StoreError>) -> Result<RetireOutcome, StoreError> {
    match result {
        Ok(retired) => Ok(RetireOutcome::Retired(Box::new(retired))),
        Err(StoreError::Blocked(block)) => Ok(RetireOutcome::Fenced(block)),
        Err(StoreError::StaleFence { .. } | StoreError::TurnMoved { .. }) => {
            Ok(RetireOutcome::Fenced(DispatchBlock::FenceMoved))
        }
        Err(error) => Err(error),
    }
}

/// An eviction candidate with the turn fence observed when it was picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub key: SessionKey,
    pub rank: u8,
    pub last_activity_ms: i64,
    pub turn: TurnFence,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckpointManifest {
    pub agent_id: String,
    pub harness_key: String,
    pub provider_key: String,
    pub account_key: String,
    pub external_session_id: Option<String>,
    pub process_gen: i64,
    pub session_gen: i64,
    pub last_delivered_ordinal: i64,
    pub written_at_ms: i64,
    pub turn: TurnFence,
}

impl CheckpointManifest {
    pub fn of(handle: &SessionHandle, turn: TurnFence, written_at_ms: i64) -> Self {
        Self {
            agent_id: handle.key.agent_id.clone(),
            harness_key: handle.key.harness_key.clone(),
            provider_key: handle.key.provider_key.clone(),
            account_key: handle.key.account_key.clone(),
            external_session_id: handle.external_session_id.clone(),
            process_gen: handle.process_gen,
            session_gen: handle.session_gen,
            last_delivered_ordinal: handle.last_delivered_ordinal,
            written_at_ms,
            turn,
        }
    }

    fn matches(&self, handle: &SessionHandle) -> bool {
        self.agent_id == handle.key.agent_id
            && self.harness_key == handle.key.harness_key
            && self.provider_key == handle.key.provider_key
            && self.account_key == handle.key.account_key
            && self.process_gen == handle.process_gen
            && self.session_gen == handle.session_gen
    }

    /// Same native session and process generation; a failed resume may have advanced `session_gen`.
    fn same_session(&self, handle: &SessionHandle) -> bool {
        self.agent_id == handle.key.agent_id
            && self.harness_key == handle.key.harness_key
            && self.provider_key == handle.key.provider_key
            && self.account_key == handle.key.account_key
            && self.process_gen == handle.process_gen
            && self.external_session_id == handle.external_session_id
    }
}

/// Writes and fsyncs (file and directory) the manifest; returns `<relative path>#sha256:<hex>`.
pub fn write_checkpoint(
    state_dir: &Path,
    manifest: &CheckpointManifest,
) -> Result<String, HibernationError> {
    let io = |error: std::io::Error| HibernationError::Checkpoint(error.to_string());
    let body = serde_json::to_vec(manifest)
        .map_err(|error| HibernationError::Checkpoint(error.to_string()))?;
    let hash = hex::encode(sha2::Sha256::digest(&body));
    let key_digest = hex::encode(sha2::Sha256::digest(
        format!(
            "{}\0{}\0{}\0{}",
            manifest.agent_id, manifest.harness_key, manifest.provider_key, manifest.account_key
        )
        .as_bytes(),
    ));
    let relative = PathBuf::from(CHECKPOINT_DIR)
        .join(&key_digest[..32])
        .join(format!(
            "p{}-s{}.json",
            manifest.process_gen, manifest.session_gen
        ));
    let target = state_dir.join(&relative);
    let dir = target
        .parent()
        .ok_or_else(|| HibernationError::Checkpoint("checkpoint has no parent".into()))?;
    create_dir_chain_durably(dir).map_err(io)?;
    let tmp = target.with_extension("json.tmp");
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp).map_err(io)?;
        file.write_all(&body).map_err(io)?;
        file.sync_all().map_err(io)?;
    }
    std::fs::rename(&tmp, &target).map_err(io)?;
    sync_dir(dir).map_err(io)?;
    let checkpoint_ref = format!("{}{CHECKPOINT_HASH_TAG}{hash}", relative.to_string_lossy());
    verify_checkpoint(state_dir, &checkpoint_ref, manifest)?;
    Ok(checkpoint_ref)
}

/// Re-reads the persisted bytes behind `checkpoint_ref` and requires them to hash to it and hold `manifest`.
pub fn verify_checkpoint(
    state_dir: &Path,
    checkpoint_ref: &str,
    manifest: &CheckpointManifest,
) -> Result<(), HibernationError> {
    if read_checkpoint(state_dir, checkpoint_ref)? == *manifest {
        Ok(())
    } else {
        Err(HibernationError::Checkpoint(format!(
            "{checkpoint_ref}: persisted manifest differs"
        )))
    }
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

/// Creates each missing directory of `dir`, fsyncing its parent so the new entry survives power loss.
fn create_dir_chain_durably(dir: &Path) -> std::io::Result<()> {
    let mut missing = Vec::new();
    let mut cursor = Some(dir);
    while let Some(path) = cursor.filter(|path| !path.as_os_str().is_empty() && !path.is_dir()) {
        missing.push(path);
        cursor = path.parent();
    }
    for path in missing.into_iter().rev() {
        match std::fs::create_dir(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            sync_dir(parent)?;
        }
    }
    Ok(())
}

/// Reads the manifest named by `checkpoint_ref`, verifying its content hash and confinement.
pub fn read_checkpoint(
    state_dir: &Path,
    checkpoint_ref: &str,
) -> Result<CheckpointManifest, HibernationError> {
    let corrupt = |why: &str| HibernationError::Checkpoint(format!("{checkpoint_ref}: {why}"));
    let (relative, expected) = checkpoint_ref
        .rsplit_once(CHECKPOINT_HASH_TAG)
        .ok_or_else(|| corrupt("missing content hash"))?;
    let relative = Path::new(relative);
    let confined = relative.starts_with(CHECKPOINT_DIR)
        && relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if !confined {
        return Err(corrupt("path escapes the checkpoint directory"));
    }
    let body =
        std::fs::read(state_dir.join(relative)).map_err(|error| corrupt(&error.to_string()))?;
    if hex::encode(sha2::Sha256::digest(&body)) != expected {
        return Err(corrupt("content hash mismatch"));
    }
    serde_json::from_slice(&body).map_err(|error| corrupt(&error.to_string()))
}

/// Outcome of a hibernated commit taken under the writer.
enum Committed {
    Hibernated(SessionHandle),
    /// A turn moved the fence; carries the `pre_spawn` reservation and the turn it was fenced on.
    TurnWon(SessionHandle, StoreError, TurnFence),
}

/// Commits `hibernated`; when the turn moved, relaunches only if `launch_fence` allows (live pin, no Stop/Pause).
fn commit_or_yield(
    tx: &mut crate::storage::Tx,
    key: &SessionKey,
    fence: store::Fence,
    checkpoint_ref: &str,
    turn: TurnFence,
) -> Result<Committed, StoreError> {
    match store::commit_hibernated(tx, key, fence, checkpoint_ref, turn) {
        Ok(handle) => Ok(Committed::Hibernated(handle)),
        Err(StoreError::TurnMoved { found, .. })
            if store::launch_fence(tx, key, found).is_err() =>
        {
            store::commit_hibernated(tx, key, fence, checkpoint_ref, found)
                .map(Committed::Hibernated)
        }
        Err(moved @ StoreError::TurnMoved { found, .. }) => {
            let reserved = store::resume_after_turn(tx, key, fence, found)?;
            Ok(Committed::TurnWon(reserved, moved, found))
        }
        Err(error) => Err(error),
    }
}

/// What the host can prove about a recorded session process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    Confirmed,
    Alive,
    Unknown,
}

#[derive(Debug, Clone)]
struct Refusal {
    session_gen: i64,
    turn: TurnFence,
    reason: String,
}

/// A refusal that will recur on every retry of the same session and turn.
fn is_permanent_refusal(error: &HibernationError) -> Option<&PoolError> {
    match error {
        HibernationError::Pool(
            refused @ (PoolError::LaunchRefused(_)
            | PoolError::TurnRejected(_)
            | PoolError::NeverRan(_)),
        ) => Some(refused),
        _ => None,
    }
}

/// Only typed non-execution or refusal proves a launch never ran; any other failure is ambiguous.
fn proves_not_started(error: &PoolError) -> bool {
    matches!(
        error,
        PoolError::NotWired { .. }
            | PoolError::LaunchRefused(_)
            | PoolError::TurnRejected(_)
            | PoolError::NeverRan(_)
    )
}

/// Drives hibernation for non-multiplexed sessions; never mutates `AgentState`, locks or fences.
pub struct Hibernator {
    daemon: Arc<AkortDaemon>,
    sampler: Arc<dyn MemorySampler>,
    clock: Arc<dyn Clock>,
    host: Arc<dyn ProcessHost>,
    adapters: BTreeMap<String, Arc<dyn RuntimeAdapter>>,
    providers: Option<Arc<akort_providers::registry::ProviderRegistry>>,
    /// `None` refuses every launch: a default spec would run in an empty cwd.
    launch_specs: Option<Arc<dyn LaunchSpecSource>>,
    config: HibernatorConfig,
    pressure: AtomicBool,
    warm: Arc<Notify>,
    idle_parks: watch::Sender<u64>,
    resume_hook: Option<Arc<dyn Fn(ResumeStep) + Send + Sync>>,
    transitions: parking_lot::Mutex<BTreeMap<SessionKey, watch::Sender<u64>>>,
    resumes: parking_lot::Mutex<BTreeMap<SessionKey, tokio::task::JoinHandle<()>>>,
    /// Permanent resume refusals, valid while the session generation and turn they were seen at hold.
    refusals: parking_lot::Mutex<BTreeMap<SessionKey, Refusal>>,
    /// Since when each session's launches fail before a runtime exists.
    failing_launches: parking_lot::Mutex<BTreeMap<SessionKey, tokio::time::Instant>>,
    launch_retry_window: Duration,
    /// Dispatch admission: once set, no new resume reserves or reaches `spawning`.
    closed: Arc<AtomicBool>,
    /// The runner's ledger; boot registers an adopted seed in it so the seed's terminal callback settles. `None` holds instead.
    ledger: Option<Arc<TurnLedger>>,
    /// Mints each launch's agent bearer in its authorization tx; `None` launches without one.
    token_authority: Option<Arc<McpTokenAuthority>>,
    /// The delegated cgroup v2 subtree contained launches join their lease scope in; `Undelegated` joins none.
    scopes: Arc<dyn ScopeFs>,
    /// Optional boot id override for deterministic reboot tests; production reads `ProcfsHost::boot_id()`.
    boot_id_override: Option<Option<String>>,
}

pub use super::session_store::DispatchBlock;
pub use crate::dispatch_gate::{DispatchGate, DispatchGateDecision, DispatchPoll, OpenGate};

const BEARER_MINT_FAILED: &str = "agent bearer: ";

/// Mints the launch's bearer at the authorized pin generation, revoking the agent's older ones, inside the authorization tx.
fn mint_launch_bearer(
    authority: &McpTokenAuthority,
    tx: &mut crate::storage::Tx,
    key: &SessionKey,
    turn: TurnFence,
) -> Result<MintedAgentToken, StoreError> {
    let refused = |reason: String| StoreError::Effect(format!("{BEARER_MINT_FAILED}{reason}"));
    let role_key = tx
        .get::<v1::Agent>(&key.agent_id)
        .map(|agent| agent.role_key.clone())
        .ok_or_else(|| refused(format!("agent {} has no record", key.agent_id)))?;
    let mission_id = tx
        .internal_ref()
        .agents
        .get(&key.agent_id)
        .map(|meta| meta.mission_id.clone())
        .ok_or_else(|| refused(format!("agent {} has no mission", key.agent_id)))?;
    let owner_epoch = tx
        .internal_ref()
        .missions
        .get(&mission_id)
        .map(|mission| mission.owner_epoch)
        .ok_or_else(|| refused(format!("mission {mission_id} has no owner epoch")))?;
    authority
        .mint_superseding_in_tx(
            tx,
            &MintTokenSpec {
                agent_id: key.agent_id.clone(),
                role_key,
                mission_id,
                owner_epoch,
                pin_generation: turn.pin_gen,
            },
        )
        .map_err(|error| refused(error.to_string()))
}

/// In the `spawning` tx: only a [`LaunchContract::Contained`] launch reserves a join into the agent's one covered
/// scope and opens its `cgroup.procs`; any other launch, or a scope that will not open, uncovers the agent's scopes.
fn authorize_scope(
    tx: &mut crate::storage::Tx,
    scopes: &dyn ScopeFs,
    agent_id: &str,
    attempt: &str,
    contract: LaunchContract,
) -> Option<ScopeJoin> {
    if contract != LaunchContract::Contained {
        cgroup::uncover_agent(tx, agent_id);
        return None;
    }
    let target = cgroup::reserve(tx, agent_id, attempt, true)?;
    match scopes.open_procs(&target.parent, &target.scope_id) {
        Ok(procs) => Some(ScopeJoin::new(procs)),
        Err(error) => {
            tracing::warn!(agent_id, scope = %target.scope_id, %error, "lease scope will not open; uncovering it");
            cgroup::revert(tx, attempt);
            cgroup::uncover_agent(tx, agent_id);
            None
        }
    }
}

/// A scope authorization the revocation voided (withdrawn, removed or settled): the launch may not register or publish.
fn authorization_voided() -> StoreError {
    StoreError::Blocked(DispatchBlock::AdmissionFenced)
}

/// Registers a launch. One issued a reservation (`join`) registers only while that reservation is still durably
/// authorized, whatever its join did; a vanished reservation reads as voided, never as unscoped. Returns the id warm
/// publication rechecks: the exact admitted identity, or the reservation of a launch that never acknowledged its
/// join (which may be outside the scope, so it is invalidated).
fn register_launch(
    tx: &mut crate::storage::Tx,
    key: &SessionKey,
    fence: store::Fence,
    launch: &SessionLaunch,
    attempt: &str,
    join: Option<&ScopeJoin>,
) -> Result<Option<String>, StoreError> {
    let Some(join) = join else {
        store::record_launch(tx, key, fence, launch)?;
        return Ok(None);
    };
    if !cgroup::authorized(tx.state(), attempt) {
        return Err(authorization_voided());
    }
    if join.outcome() != Some(JoinOutcome::Joined) {
        cgroup::invalidate(tx, attempt);
        store::record_launch(tx, key, fence, launch)?;
        return Ok(Some(attempt.to_owned()));
    }
    store::record_launch(tx, key, fence, launch)?;
    let process = store::session_process(tx, key).ok_or_else(|| {
        StoreError::Corrupt(format!("{key:?}: joined launch without an identity"))
    })?;
    if !cgroup::admit(tx, attempt, &process) {
        return Err(authorization_voided());
    }
    Ok(Some(cgroup::member_key(
        process.pid,
        &process.start_identity,
    )))
}

/// Whether a failed launch provably ran nothing: the launcher's join evidence outranks the adapter's error mapping,
/// except that a joined launcher known dead before it released its program ran nothing either.
fn failed_unstarted(join: Option<&ScopeJoin>, error: &PoolError) -> bool {
    match join.and_then(ScopeJoin::outcome) {
        Some(JoinOutcome::Refused) => true,
        Some(JoinOutcome::Joined) => matches!(error, PoolError::NeverRan(_)),
        Some(JoinOutcome::Unconfirmed) => false,
        None => proves_not_started(error),
    }
}

/// Revokes a launch's bearer in the tx that proves the launch never ran.
fn revoke_launch_bearer(
    tx: &mut crate::storage::Tx,
    token_id: Option<&str>,
) -> Result<(), StoreError> {
    if let Some(token_id) = token_id {
        crate::mcp::auth::revoke_token_in_tx(tx, token_id).map_err(|rejection| {
            StoreError::Effect(format!("revoke agent bearer: {rejection:?}"))
        })?;
    }
    Ok(())
}

impl DispatchGate for Hibernator {
    fn await_dispatchable<'a>(&'a self, agent_id: &'a str) -> crate::Io<'a, DispatchGateDecision> {
        Box::pin(self.dispatch_gate(agent_id))
    }

    fn poll_dispatchable(self: Arc<Self>, agent_id: String) -> crate::Io<'static, DispatchPoll> {
        Box::pin(async move { self.poll_gate(agent_id).await })
    }

    fn resume_cold(self: Arc<Self>, key: SessionKey) {
        self.ensure_resume(key);
    }

    fn refusal_spent(&self, agent_id: &str) {
        self.refusals
            .lock()
            .retain(|key, _| key.agent_id != agent_id);
    }

    fn admission_open(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }
}

/// Durable resume boundaries, each committed in its own writer transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeStep {
    /// `resuming`/`pre_spawn` committed; nothing dispatched yet.
    Reserved,
    /// `spawning` committed; the adapter is about to be dispatched.
    Spawning,
    /// The launch identity is persisted; `warm` is not committed yet.
    LaunchRecorded,
    /// Shutdown's drain deadline passed and the unsettled resume was durably fenced.
    ShutdownFenced,
}

impl Hibernator {
    pub fn new(
        daemon: Arc<AkortDaemon>,
        sampler: Arc<dyn MemorySampler>,
        clock: Arc<dyn Clock>,
        host: Arc<dyn ProcessHost>,
    ) -> Self {
        let config = HibernatorConfig::from_daemon(&daemon);
        Self {
            daemon,
            sampler,
            clock,
            host,
            adapters: BTreeMap::new(),
            providers: None,
            launch_specs: None,
            config,
            pressure: AtomicBool::new(false),
            warm: Arc::new(Notify::new()),
            idle_parks: watch::Sender::new(0),
            resume_hook: None,
            transitions: parking_lot::Mutex::new(BTreeMap::new()),
            resumes: parking_lot::Mutex::new(BTreeMap::new()),
            refusals: parking_lot::Mutex::new(BTreeMap::new()),
            failing_launches: parking_lot::Mutex::new(BTreeMap::new()),
            launch_retry_window: LAUNCH_RETRY_WINDOW,
            closed: Arc::new(AtomicBool::new(false)),
            ledger: None,
            token_authority: None,
            scopes: Arc::new(Undelegated),
            boot_id_override: None,
        }
    }

    /// Overrides the OS boot id used for reboot-proof verification (tests only).
    pub fn with_boot_id(mut self, boot_id: Option<String>) -> Self {
        self.boot_id_override = Some(boot_id);
        self
    }

    fn current_boot_id(&self) -> Option<String> {
        match &self.boot_id_override {
            Some(overridden) => overridden.clone(),
            None => crate::process::ProcfsHost::boot_id(),
        }
    }

    /// Ensures this OS process holds a process-lifetime verified `flock:v1:` lease inside `state_dir/instances`
    /// when its daemon fell back to a legacy UUID instance id.
    fn ensure_self_flock_binding(&self) -> Option<String> {
        let state_dir = self.daemon.state_dir();
        if state_dir.as_os_str().is_empty() {
            return None;
        }
        let dir = state_dir.join("instances");
        crate::daemon::DaemonInstance::process_flock_in(&dir)
            .ok()
            .map(|instance| instance.encode())
    }

    /// The owning daemon's instance; an in-process runtime never outlives it, and rebuilding a hibernator keeps it.
    pub(crate) fn instance(&self) -> &str {
        self.daemon.instance_id()
    }

    /// Boot's read-only authority; in-process runtimes count as gone only once every earlier daemon process of this
    /// store, this one on a same-process reopen, is verifiably gone.
    fn boot(&self) -> Authority {
        Authority::ReadOnly {
            fresh_boot: self.fresh_boot(),
        }
    }

    fn fresh_boot(&self) -> bool {
        self.daemon
            .predecessors()
            .iter()
            .all(|process| process.verifiably_gone(self.host.as_ref()))
    }

    /// Whether a stamped daemon instance is verifiably gone, for use inside a store tx.
    fn instance_gone(&self) -> impl Fn(&str) -> bool + Send + 'static {
        let host = self.host.clone();
        move |instance| crate::daemon::instance_gone(instance, host.as_ref())
    }

    /// Joins every contained launch into its agent's covered lease scope under this delegated subtree.
    pub fn with_scope_fs(mut self, scopes: Arc<dyn ScopeFs>) -> Self {
        self.scopes = scopes;
        self
    }

    /// Mints each launch's agent bearer in its authorization tx and hands it to the adapter as `AKORT_AGENT_TOKEN`.
    pub fn with_token_authority(mut self, authority: Arc<McpTokenAuthority>) -> Self {
        self.token_authority = Some(authority);
        self
    }

    /// The ledger terminal callbacks settle through; required for boot to adopt an acknowledged seed.
    pub fn with_ledger(mut self, ledger: Arc<TurnLedger>) -> Self {
        self.ledger = Some(ledger);
        self
    }

    /// Runs `hook` after each durable resume step; tests use it to inject a crash between steps.
    pub fn with_resume_hook(mut self, hook: Arc<dyn Fn(ResumeStep) + Send + Sync>) -> Self {
        self.resume_hook = Some(hook);
        self
    }

    fn transition_watch(&self, key: &SessionKey) -> watch::Receiver<u64> {
        self.transitions
            .lock()
            .entry(key.clone())
            .or_insert_with(|| watch::Sender::new(0))
            .subscribe()
    }

    /// Wakes dispatch gates waiting on `key` after one of its transitions committed.
    fn transitioned(&self, key: &SessionKey) {
        if let Some(sender) = self.transitions.lock().get(key) {
            sender.send_modify(|count| *count += 1);
        }
    }

    async fn dispatch_gate(&self, agent_id: &str) -> DispatchGateDecision {
        let mut entry_turn = None;
        loop {
            let (check, turn, refused) = match self.cold_check(agent_id).await {
                Ok(checked) => checked,
                Err(error) => {
                    return DispatchGateDecision::Blocked(DispatchBlock::ResumeFailed {
                        reason: error.to_string(),
                    });
                }
            };
            if let DispatchCheck::Blocked(block) = check {
                return DispatchGateDecision::Blocked(block);
            }
            if *entry_turn.get_or_insert(turn) != turn {
                return DispatchGateDecision::Blocked(DispatchBlock::FenceMoved);
            }
            if let Some(refused) = refused {
                return DispatchGateDecision::Blocked(refused);
            }
            let DispatchCheck::Cold(key) = check else {
                return DispatchGateDecision::Ready;
            };
            match self.wake(&key).await {
                Ok(WakeOutcome::Fenced(fence)) => {
                    return DispatchGateDecision::Blocked(fence.into());
                }
                Ok(WakeOutcome::Superseded(block)) => return DispatchGateDecision::Blocked(block),
                Ok(WakeOutcome::NotWakeable(_)) => self.await_key(&key).await,
                Ok(_) => {}
                Err(error) => {
                    return DispatchGateDecision::Blocked(match is_permanent_refusal(&error) {
                        Some(refused) => DispatchBlock::ResumeRefused {
                            reason: refused.shown(&key.harness_key),
                        },
                        None => DispatchBlock::ResumeFailed {
                            reason: error.to_string(),
                        },
                    });
                }
            }
        }
    }

    async fn poll_gate(self: Arc<Self>, agent_id: String) -> DispatchPoll {
        match self.cold_check(&agent_id).await {
            Ok((DispatchCheck::Cold(_), _, Some(refused))) => DispatchPoll::Blocked(refused),
            Ok((check, ..)) => self.poll_check(check),
            Err(error) => DispatchPoll::Blocked(DispatchBlock::ResumeFailed {
                reason: error.to_string(),
            }),
        }
    }

    fn poll_check(self: Arc<Self>, check: DispatchCheck) -> DispatchPoll {
        match check {
            DispatchCheck::Authorized(_) => DispatchPoll::Ready,
            DispatchCheck::Cold(_) if self.closed.load(Ordering::SeqCst) => {
                DispatchPoll::Blocked(DispatchBlock::ShuttingDown)
            }
            DispatchCheck::Cold(key) => {
                self.ensure_resume(key);
                DispatchPoll::Pending
            }
            DispatchCheck::Blocked(block) => DispatchPoll::Blocked(block),
        }
    }

    /// Waits for `key`'s in-flight `hibernating`/`resuming` transition, if any.
    async fn await_key(&self, key: &SessionKey) {
        let target = key.clone();
        if let Ok(Some(handle)) =
            store::write(&self.daemon, move |tx| store::load(tx.sql, &target)).await
            && matches!(
                handle.state,
                HandleState::Hibernating | HandleState::Resuming
            )
        {
            self.await_transition(&handle).await;
        }
    }

    /// Starts the supervised resume task for `key` unless one is already in flight.
    fn ensure_resume(self: &Arc<Self>, key: SessionKey) {
        let mut resumes = self.resumes.lock();
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        resumes.retain(|_, task| !task.is_finished());
        if resumes.contains_key(&key) {
            return;
        }
        let (me, target) = (Arc::clone(self), key.clone());
        resumes.insert(
            key,
            tokio::spawn(async move { me.resume_for_dispatch(&target).await }),
        );
    }

    /// Drives one cold session to a settled state; the warm commit notifies the outbox worker.
    async fn resume_for_dispatch(&self, key: &SessionKey) {
        loop {
            let target = key.clone();
            let handle =
                match store::write(&self.daemon, move |tx| store::load(tx.sql, &target)).await {
                    Ok(Some(handle)) => handle,
                    Ok(None) => return,
                    Err(error) => {
                        tracing::warn!(?key, %error, "dispatch resume could not read its session");
                        return;
                    }
                };
            match handle.state {
                HandleState::Hibernated => match self.wake(key).await {
                    Ok(WakeOutcome::NotWakeable(
                        HandleState::Hibernating | HandleState::Resuming,
                    )) => {}
                    Ok(_) => {
                        crate::internal::outbox_notify(&self.daemon).notify_one();
                        return;
                    }
                    Err(error) => {
                        if is_permanent_refusal(&error).is_some() {
                            crate::internal::outbox_notify(&self.daemon).notify_one();
                        }
                        tracing::warn!(?key, %error, "dispatch resume failed; the outbox retries on backoff");
                        return;
                    }
                },
                HandleState::Hibernating | HandleState::Resuming => {
                    self.await_transition(&handle).await;
                }
                _ => {
                    crate::internal::outbox_notify(&self.daemon).notify_one();
                    return;
                }
            }
        }
    }

    /// Waits for every in-flight dispatch resume to finish.
    pub async fn join_resumes(&self) {
        let tasks: Vec<_> = std::mem::take(&mut *self.resumes.lock())
            .into_values()
            .collect();
        for task in tasks {
            let _ = task.await;
        }
    }

    /// Closes dispatch admission: no new resume starts, reserves or reaches `spawning`.
    pub fn close_admission(&self) {
        let _resumes = self.resumes.lock();
        self.closed.store(true, Ordering::SeqCst);
    }

    /// Closes admission; resumes unsettled at `deadline` are held identity-unknown and get until `late_deadline` to record a launch.
    pub async fn drain(&self, deadline: tokio::time::Instant, late_deadline: tokio::time::Instant) {
        self.close_admission();
        let tasks = std::mem::take(&mut *self.resumes.lock());
        let mut late = Vec::new();
        for (key, mut task) in tasks {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                self.fence_unsettled(&key).await;
                late.push((key, task));
            }
        }
        let mut all_resumes_settled = true;
        for (key, task) in late {
            if tokio::time::timeout_at(late_deadline, task).await.is_err() {
                all_resumes_settled = false;
                tracing::warn!(
                    ?key,
                    "launch never returned before shutdown; held as an identity-unknown orphan"
                );
            }
        }
        if all_resumes_settled {
            self.drain_in_process_handoff(late_deadline).await;
        }
    }

    /// Shutdown handoff for in-process adapters: terminates every active/held in-process session owned by this daemon
    /// within `deadline`, verifies no open in-process attempt stamped by this daemon remains uncovered, and only then
    /// records a self-attested `CleanDrain` for `self.instance()`.
    async fn drain_in_process_handoff(&self, deadline: tokio::time::Instant) {
        let in_process_harnesses: std::collections::BTreeSet<String> = self
            .adapters
            .iter()
            .filter(|(_, adapter)| adapter.runtime_class() == RuntimeClass::InProcess)
            .map(|(key, _)| key.clone())
            .collect();
        if in_process_harnesses.is_empty() {
            return;
        }
        let self_instance = self.instance().to_owned();
        let snapshot = store::write(&self.daemon, move |tx| {
            let mut rows = store::list(tx.sql, None)?;
            rows.retain(|handle| {
                handle.state != HandleState::Hibernated
                    && in_process_harnesses.contains(&handle.key.harness_key)
            });
            let mut entries = Vec::with_capacity(rows.len());
            let mut covered_attempts = std::collections::BTreeSet::new();
            for handle in rows {
                let process = store::session_process(tx, &handle.key);
                let turn_open = store::turn_open_on(tx, &handle.key)?;
                let attempt = store::open_attempt_on(tx, &handle);
                let binding_matches = match &attempt {
                    Some(open) => {
                        let matched = handle.session_gen == open.session_gen
                            && !open.session_bind_token.is_empty()
                            && handle.session_bind_token.as_deref()
                                == Some(open.session_bind_token.as_str());
                        if matched {
                            covered_attempts.insert((
                                handle.key.agent_id.clone(),
                                open.intent_key.clone(),
                                open.session_gen,
                                open.session_bind_token.clone(),
                            ));
                        }
                        matched
                    }
                    None => !turn_open,
                };
                entries.push((
                    handle,
                    process,
                    turn_open,
                    attempt.is_some(),
                    binding_matches,
                ));
            }
            // Any open in-process attempt owned by this daemon must be covered by a matching handle we terminate.
            let uncovered_open_attempt = tx.internal_ref().agents.iter().any(|(agent_id, meta)| {
                let Some(open) = meta.active_attempt.as_ref() else {
                    return false;
                };
                let owned_here = match meta.attempt_daemon.as_ref() {
                    Some(stamp) => {
                        stamp.names(open) && stamp.in_process && stamp.instance == self_instance
                    }
                    None => in_process_harnesses.contains(&open.key.harness_key),
                };
                owned_here
                    && !covered_attempts.contains(&(
                        agent_id.clone(),
                        open.intent_key.clone(),
                        open.session_gen,
                        open.session_bind_token.clone(),
                    ))
            });
            Ok((entries, uncovered_open_attempt))
        })
        .await;
        let Ok((handles, uncovered_open_attempt)) = snapshot else {
            return;
        };
        let mut all_stopped = !uncovered_open_attempt;
        for (handle, process, turn_open, has_attempt, binding_matches) in handles {
            if !all_stopped {
                break;
            }
            let Ok(adapter) = self.adapter(&handle.key) else {
                all_stopped = false;
                break;
            };
            let launch = store::launch_of(&handle, process.as_ref());
            let first = match tokio::time::timeout_at(deadline, adapter.terminate(&launch)).await {
                Ok(result) => result,
                Err(_) => {
                    all_stopped = false;
                    break;
                }
            };
            match first {
                Ok(TerminateOutcome::Unbound) if !has_attempt || binding_matches => {}
                Ok(TerminateOutcome::Signaled) if !has_attempt || binding_matches => {
                    match tokio::time::timeout_at(deadline, adapter.terminate(&launch)).await {
                        Ok(Ok(TerminateOutcome::Unbound | TerminateOutcome::NotRunning)) => {}
                        _ => {
                            all_stopped = false;
                            break;
                        }
                    }
                }
                // Bare `NotRunning` never proves an open turn or cancel stopped (a replacement adapter returns it
                // while the original binding is still live). Only an idle handle with no open turn/cancel accepts it.
                Ok(TerminateOutcome::NotRunning) if !turn_open => {}
                Ok(
                    TerminateOutcome::Unbound
                    | TerminateOutcome::Signaled
                    | TerminateOutcome::NotRunning
                    | TerminateOutcome::SignaledLeaderOnly,
                )
                | Err(_) => {
                    all_stopped = false;
                    break;
                }
            }
        }
        if all_stopped {
            let instance = self.instance().to_owned();
            if let Err(error) = store::write(&self.daemon, move |tx| {
                store::record_self_clean_drain(tx, &instance)
            })
            .await
            {
                tracing::warn!(%error, "could not record clean-drain handoff at shutdown");
            }
        }
    }

    /// Past the drain deadline: an unstarted reservation reverts, a launch in `spawning` is held with its identity.
    async fn fence_unsettled(&self, key: &SessionKey) {
        let target = key.clone();
        let fenced = store::write(&self.daemon, move |tx| {
            let Some(handle) = store::load(tx.sql, &target)? else {
                return Ok(None);
            };
            match (handle.state, handle.launch_marker) {
                (HandleState::Resuming, LaunchMarker::PreSpawn) => {
                    store::cancel_reservation(tx, &target, handle.fence()).map(Some)
                }
                (HandleState::Resuming, LaunchMarker::Spawning) => {
                    store::hold_unconfirmed_launch(tx, &target, handle.fence()).map(Some)
                }
                (HandleState::Resuming, _) => {
                    store::hold_for_recovery(tx, &target, handle.fence()).map(Some)
                }
                _ => Ok(None),
            }
        })
        .await;
        match fenced {
            Ok(Some(handle)) => {
                tracing::warn!(?key, state = ?handle.state, "resume did not settle before shutdown; fenced");
                self.transitioned(key);
                self.resume_step(ResumeStep::ShutdownFenced);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(?key, %error, "could not fence an unsettled resume at shutdown")
            }
        }
    }

    /// A session just committed `warm`: wake the idle `run` loop and the agent outbox worker.
    fn committed_warm(&self) {
        self.warm.notify_one();
        crate::internal::outbox_notify(&self.daemon).notify_one();
    }

    /// Waits for an in-flight `hibernating`/`resuming` handle to commit its next state.
    async fn await_transition(&self, seen: &SessionHandle) {
        let mut changed = self.transition_watch(&seen.key);
        changed.mark_unchanged();
        let key = seen.key.clone();
        let current = store::write(&self.daemon, move |tx| store::load(tx.sql, &key)).await;
        let still_in_flight = matches!(current, Ok(Some(handle)) if handle.fence() == seen.fence());
        if still_in_flight {
            let _ = changed.changed().await;
        }
    }

    fn resume_step(&self, step: ResumeStep) {
        if let Some(hook) = &self.resume_hook {
            hook(step);
        }
    }

    pub fn with_adapter(
        mut self,
        harness_key: impl Into<String>,
        adapter: Arc<dyn RuntimeAdapter>,
    ) -> Self {
        self.adapters.insert(harness_key.into(), adapter);
        self
    }

    /// Registers every adapter of `registry` under its adapter key as the harness key.
    pub fn with_registry(mut self, registry: &RuntimeTable) -> Self {
        for adapter_key in registry.adapter_keys() {
            if let Some(adapter) = registry.get(adapter_key) {
                self.adapters.insert(adapter_key.to_owned(), adapter);
            }
        }
        self
    }

    /// Required before any launch: resolves each `LaunchSpec`; an unresolvable spec fails as a never-started `LaunchRefused`.
    pub fn with_launch_specs(mut self, source: Arc<dyn LaunchSpecSource>) -> Self {
        self.launch_specs = Some(source);
        self
    }

    pub fn with_config(mut self, config: HibernatorConfig) -> Self {
        self.config = config;
        self
    }

    pub fn config(&self) -> HibernatorConfig {
        self.config
    }

    pub fn under_pressure(&self) -> bool {
        self.pressure.load(Ordering::SeqCst)
    }

    /// Call after any session becomes warm outside this hibernator so an idle `run` loop resumes.
    pub fn notify_warm(&self) {
        self.warm.notify_one();
    }

    fn adapter(&self, key: &SessionKey) -> Result<Arc<dyn RuntimeAdapter>, HibernationError> {
        self.adapters
            .get(&key.harness_key)
            .cloned()
            .ok_or_else(|| HibernationError::UnknownHarness(key.harness_key.clone()))
    }

    fn evictable_harnesses(&self) -> BTreeMap<String, bool> {
        self.adapters
            .iter()
            .map(|(key, adapter)| {
                (
                    key.clone(),
                    adapter.runtime_class() == RuntimeClass::PerSessionSubprocess,
                )
            })
            .collect()
    }

    fn now_ms(&self) -> i64 {
        self.clock.now().timestamp_millis()
    }

    /// Samples RAM and applies hysteresis; a failed sample clears pressure so only idle eviction runs.
    fn sample(&self) -> Option<f64> {
        match self.sampler.used_pct() {
            Ok(used) => {
                if used >= self.config.high_pct {
                    self.pressure.store(true, Ordering::SeqCst);
                } else if used <= self.config.low_pct {
                    self.pressure.store(false, Ordering::SeqCst);
                }
                Some(used)
            }
            Err(error) => {
                tracing::warn!(%error, "memory sample failed; pressure eviction disabled this tick");
                self.pressure.store(false, Ordering::SeqCst);
                None
            }
        }
    }

    /// Ticks every `interval` only while candidates exist; boot reconciliation is the caller's job.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>, interval: Duration) {
        loop {
            if *shutdown.borrow() {
                return;
            }
            let active = self
                .has_warm_subprocess_sessions()
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "hibernation candidate scan failed");
                    true
                });
            if active && let Err(error) = self.tick().await {
                tracing::warn!(%error, "hibernation tick failed");
            }
            if !active {
                self.idle_parks.send_modify(|parks| *parks += 1);
            }
            let stopped = tokio::select! {
                changed = shutdown.changed() => changed.is_err() || *shutdown.borrow(),
                () = tokio::time::sleep(interval), if active => false,
                () = self.warm.notified(), if !active => false,
            };
            if stopped {
                return;
            }
        }
    }

    /// Counts how often `run` has parked waiting for a warm session.
    pub fn idle_parks(&self) -> watch::Receiver<u64> {
        self.idle_parks.subscribe()
    }

    /// Spawns `run` with the production cadence, stopping when the daemon shuts down.
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        let shutdown = self.daemon.shutdown_receiver();
        tokio::spawn(async move {
            self.run(shutdown, SAMPLE_INTERVAL).await;
            let now = tokio::time::Instant::now();
            self.drain(now + RESUME_DRAIN, now + 2 * RESUME_DRAIN).await;
        })
    }

    /// Spawns `run` until `shutdown` flips or the daemon shuts down; the caller drains via `shutdown_dispatch`.
    pub fn spawn_until(
        self: Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let mut daemon_shutdown = self.daemon.shutdown_receiver();
        let (stop, stopped) = watch::channel(false);
        tokio::spawn(async move {
            let either = async {
                tokio::select! {
                    _ = shutdown.wait_for(|stop| *stop) => {}
                    _ = daemon_shutdown.wait_for(|stop| *stop) => {}
                }
                self.close_admission();
                stop.send_replace(true);
            };
            tokio::join!(either, self.run(stopped, SAMPLE_INTERVAL));
        })
    }

    async fn has_warm_subprocess_sessions(&self) -> Result<bool, HibernationError> {
        let evictable = self.evictable_harnesses();
        let warm = self
            .daemon
            .query_ledger(|sql| Ok(store::list(sql, Some(HandleState::Warm))))
            .await
            .map_err(|status| StoreError::Writer(status.to_string()))??;
        Ok(warm
            .iter()
            .any(|handle| evictable.get(&handle.key.harness_key).copied() == Some(true)))
    }

    /// Warm non-multiplexed sessions of evictable agents, in eviction order, with their turn fences.
    pub async fn candidates(&self) -> Result<Vec<Candidate>, HibernationError> {
        let evictable = self.evictable_harnesses();
        Ok(store::write(&self.daemon, move |tx| {
            let warm = store::list(tx.sql, Some(HandleState::Warm))?;
            let mut ranked: Vec<Candidate> = warm
                .into_iter()
                .filter(|handle| evictable.get(&handle.key.harness_key).copied() == Some(true))
                .filter_map(|handle| {
                    let rank = agent_rank(tx, &handle.key.agent_id)?;
                    let turn = store::turn_fence(tx, &handle.key.agent_id);
                    Some(Candidate {
                        key: handle.key,
                        rank,
                        last_activity_ms: handle.last_activity_ms,
                        turn,
                    })
                })
                .collect();
            ranked.sort_by(|a, b| {
                (a.rank, a.last_activity_ms, &a.key).cmp(&(b.rank, b.last_activity_ms, &b.key))
            });
            Ok(ranked)
        })
        .await?)
    }

    /// One hibernation pass: idle sessions always, then LRU-by-priority while under RAM pressure.
    pub async fn tick(&self) -> Result<TickReport, HibernationError> {
        let mut used_pct = self.sample();
        let now_ms = self.now_ms();
        let candidates = self.candidates().await?;
        let mut report = TickReport {
            used_pct,
            pressure: self.under_pressure(),
            hibernated: Vec::new(),
            skipped: Vec::new(),
        };
        for candidate in candidates {
            let idle =
                now_ms.saturating_sub(candidate.last_activity_ms) >= self.config.idle_hibernate_ms;
            let trigger = if idle {
                Trigger::Idle
            } else if self.under_pressure() {
                Trigger::Pressure
            } else {
                continue;
            };
            match self.hibernate_candidate(&candidate).await {
                Ok(_) => {
                    report.hibernated.push((candidate.key, trigger));
                    if self.under_pressure() {
                        used_pct = self.sample();
                    }
                }
                Err(error) => report.skipped.push((candidate.key, error)),
            }
        }
        report.used_pct = used_pct;
        report.pressure = self.under_pressure();
        Ok(report)
    }

    /// Fenced `warm → hibernating → hibernated` for one session, fenced on the current turn.
    pub async fn hibernate(&self, key: &SessionKey) -> Result<SessionHandle, HibernationError> {
        let agent_id = key.agent_id.clone();
        let turn =
            store::write(&self.daemon, move |tx| Ok(store::turn_fence(tx, &agent_id))).await?;
        self.hibernate_fenced(key, turn, None).await
    }

    /// Hibernates a picked candidate; fails if its turn, pin or activity advanced since the pick.
    pub async fn hibernate_candidate(
        &self,
        candidate: &Candidate,
    ) -> Result<SessionHandle, HibernationError> {
        self.hibernate_fenced(
            &candidate.key,
            candidate.turn,
            Some(candidate.last_activity_ms),
        )
        .await
    }

    async fn hibernate_fenced(
        &self,
        key: &SessionKey,
        turn: TurnFence,
        picked_activity_ms: Option<i64>,
    ) -> Result<SessionHandle, HibernationError> {
        let outcome = self.hibernate_once(key, turn, picked_activity_ms).await;
        self.transitioned(key);
        outcome
    }

    async fn hibernate_once(
        &self,
        key: &SessionKey,
        turn: TurnFence,
        picked_activity_ms: Option<i64>,
    ) -> Result<SessionHandle, HibernationError> {
        let adapter = self.adapter(key)?;
        let target = key.clone();
        let (handle, process) = store::write(&self.daemon, move |tx| {
            let handle = store::load(tx.sql, &target)?
                .ok_or_else(|| StoreError::NotFound(target.clone()))?;
            if agent_rank(tx, &target.agent_id).is_none() {
                return Err(StoreError::Busy(Busy::AgentActive));
            }
            if picked_activity_ms.is_some_and(|picked| picked != handle.last_activity_ms) {
                return Err(StoreError::Busy(Busy::ActivityMoved));
            }
            let handle = store::begin_hibernate(tx, &target, handle.fence(), turn)?;
            Ok((handle, store::session_process(tx, &target)))
        })
        .await?;
        let launch = store::launch_of(&handle, process.as_ref());
        let fence = handle.fence();
        let checkpointed = self.checkpoint(&handle, turn).await;
        let stopped = self
            .stop_runtime(adapter.as_ref(), &launch, process.as_ref())
            .await;
        match (checkpointed, stopped) {
            (Ok(checkpoint_ref), Ok(())) => {
                let target = key.clone();
                let committed = store::write(&self.daemon, move |tx| {
                    commit_or_yield(tx, &target, fence, &checkpoint_ref, turn)
                })
                .await?;
                match committed {
                    Committed::Hibernated(handle) => Ok(handle),
                    Committed::TurnWon(reserved, moved, turn) => {
                        self.launch_reserved(&adapter, key, reserved, turn).await?;
                        Err(moved.into())
                    }
                }
            }
            (Err(error), _) | (_, Err(error)) => {
                let target = key.clone();
                store::write(&self.daemon, move |tx| {
                    store::hold_for_recovery(tx, &target, fence)
                })
                .await?;
                Err(error)
            }
        }
    }

    /// Terminates `launch` and proves it stopped: `NotRunning` or a verified `Unbound` from a host-owned session, else a confirmed exit (a bare `Signaled` proves nothing).
    async fn stop_runtime(
        &self,
        adapter: &dyn RuntimeAdapter,
        launch: &SessionLaunch,
        process: Option<&v1::OwnedProcess>,
    ) -> Result<(), HibernationError> {
        match adapter.terminate(launch).await {
            Ok(TerminateOutcome::NotRunning | TerminateOutcome::Unbound)
                if process.is_none()
                    && adapter.runtime_class() != RuntimeClass::PerSessionSubprocess =>
            {
                Ok(())
            }
            Ok(_) => match self.await_exit(process).await {
                Exit::Confirmed => Ok(()),
                Exit::Alive => Err(HibernationError::ExitTimeout),
                Exit::Unknown => Err(HibernationError::ExitUnconfirmed),
            },
            Err(error) => Err(error.into()),
        }
    }

    /// Retires a restart's source session so its descendant starts fresh; a warm source cancels its open turn by provider identity, stops, and commits, a cold one commits directly.
    pub async fn retire(
        &self,
        key: &SessionKey,
        plan: RetirePlan,
    ) -> Result<RetireOutcome, HibernationError> {
        let adapter = self.adapter(key)?;
        let outcome = self.retire_once(adapter, key, plan).await;
        self.transitioned(key);
        outcome
    }

    async fn retire_once(
        &self,
        adapter: Arc<dyn RuntimeAdapter>,
        key: &SessionKey,
        plan: RetirePlan,
    ) -> Result<RetireOutcome, HibernationError> {
        let target = key.clone();
        let RetirePlan {
            claim,
            origin,
            source,
        } = plan;
        if source.state == HandleState::Hibernated {
            return store::write(&self.daemon, move |tx| {
                fenced(store::commit_retired(tx, &target, source, origin, &claim))
            })
            .await
            .map_err(Into::into);
        }
        let begin_claim = claim.clone();
        let begun = store::write(&self.daemon, move |tx| {
            let open = store::load(tx.sql, &target)?
                .and_then(|handle| store::open_attempt_on(tx, &handle));
            match store::begin_retire(tx, &target, source, origin, &begin_claim) {
                Ok(handle) => Ok(Ok((handle, store::session_process(tx, &target), open))),
                Err(error) => fenced(Err(error)).map(Err),
            }
        })
        .await?;
        let (handle, process, open) = match begun {
            Ok(begun) => begun,
            Err(outcome) => return Ok(outcome),
        };
        let fence = handle.fence();
        let launch = store::launch_of(&handle, process.as_ref());
        let cancelled = match &open {
            Some(attempt) => self.cancel_open(adapter.as_ref(), &launch, attempt).await,
            None => true,
        };
        let stopped = match cancelled {
            true => self
                .stop_runtime(adapter.as_ref(), &launch, process.as_ref())
                .await
                .is_ok(),
            false => false,
        };
        if stopped {
            let target = key.clone();
            let committed = store::write(&self.daemon, move |tx| {
                match fenced(store::commit_retired(tx, &target, fence, origin, &claim))? {
                    // The restart went stale while its source stopped: keep the native session for a later resume.
                    RetireOutcome::Fenced(block) => store::abandon_retire(tx, &target, fence)
                        .map(|_| RetireOutcome::Fenced(block)),
                    outcome => Ok(outcome),
                }
            })
            .await;
            match committed {
                Ok(outcome) => return Ok(outcome),
                Err(error) => {
                    tracing::warn!(?key, %error, "retire stopped its source but could not commit; held")
                }
            }
        }
        self.hold(key.clone(), fence).await?;
        Ok(RetireOutcome::RecoveryHold)
    }

    /// Cancels an open attempt before terminate, since a shared host keeps running a turn past its session's unbind; true only when the turn is proven over or dies with the process.
    async fn cancel_open(
        &self,
        adapter: &dyn RuntimeAdapter,
        launch: &SessionLaunch,
        attempt: &ActiveAttempt,
    ) -> bool {
        let turn = turn_of(attempt);
        match provider_turn_id_of(attempt) {
            Some(id) => !matches!(
                adapter.cancel_provider_turn(launch, &turn, id).await,
                CancelOutcome::Unknown
            ),
            None => adapter.runtime_class() != RuntimeClass::Multiplexed,
        }
    }

    /// `reserve_delivery`'s gate (revalidation, claim, `Reserved` attempt, optional progress) in one tx; any refusal rolls all of it back.
    #[allow(clippy::too_many_arguments)]
    pub async fn reserve_delivery(
        &self,
        auth: &store::DispatchAuthorization,
        key: &SessionKey,
        session_gen: i64,
        launch: &SessionLaunch,
        claim: &store::OutboxClaim,
        attempt: ActiveAttempt,
        progress: Option<RestartProgress>,
    ) -> Result<(), DispatchBlock> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(DispatchBlock::ShuttingDown);
        }
        let (auth, key, launch, claim) = (auth.clone(), key.clone(), launch.clone(), claim.clone());
        let instance = self.instance().to_owned();
        let in_process = self
            .adapters
            .get(&key.harness_key)
            .is_some_and(|adapter| adapter.runtime_class() == RuntimeClass::InProcess);
        let self_flock_binding = (in_process
            && crate::daemon::DaemonInstance::is_legacy_uuid(&instance))
        .then(|| self.ensure_self_flock_binding())
        .flatten();
        store::write(&self.daemon, move |tx| {
            let reserved = attempt.clone();
            let outcome = store::reserve_delivery(
                tx,
                &auth,
                &key,
                session_gen,
                &launch,
                &claim,
                attempt,
                progress.as_ref(),
            )?;
            if outcome.is_ok() {
                store::record_attempt_daemon(tx, &key.agent_id, &reserved, &instance, in_process);
                if let Some(bound) = &self_flock_binding {
                    let _ = store::record_self_process_handoff(tx, &instance, bound);
                }
            }
            Ok(outcome)
        })
        .await
        .map_err(|error| match error {
            StoreError::Blocked(block) => block,
            error => DispatchBlock::ResumeFailed {
                reason: error.to_string(),
            },
        })?
    }

    /// Writes the manifest outside the writer, then records its ref on the still-`hibernating` row.
    async fn checkpoint(
        &self,
        handle: &SessionHandle,
        turn: TurnFence,
    ) -> Result<String, HibernationError> {
        let state_dir = self.daemon.state_dir().to_owned();
        let manifest = CheckpointManifest::of(handle, turn, self.now_ms());
        let checkpoint_ref =
            tokio::task::spawn_blocking(move || write_checkpoint(&state_dir, &manifest))
                .await
                .map_err(|error| HibernationError::Checkpoint(error.to_string()))??;
        let (target, recorded, fence) =
            (handle.key.clone(), checkpoint_ref.clone(), handle.fence());
        store::write(&self.daemon, move |tx| {
            store::record_checkpoint(tx, &target, fence, &recorded)
        })
        .await?;
        Ok(checkpoint_ref)
    }

    /// What procfs proves about a recorded session process right now; no recorded process proves nothing.
    pub(crate) fn exit_now(&self, process: Option<&v1::OwnedProcess>) -> Exit {
        match process {
            Some(p) => match self.host.inspect(p.pid, &p.start_identity) {
                Liveness::Alive => Exit::Alive,
                Liveness::Exited | Liveness::Reused => Exit::Confirmed,
                Liveness::Unknown => Exit::Unknown,
            },
            None => Exit::Unknown,
        }
    }

    /// Waits up to `exit_timeout` for the process to leave `Alive`.
    async fn await_exit(&self, process: Option<&v1::OwnedProcess>) -> Exit {
        let deadline = tokio::time::Instant::now() + self.config.exit_timeout;
        loop {
            let exit = self.exit_now(process);
            if exit != Exit::Alive || tokio::time::Instant::now() >= deadline {
                return exit;
            }
            // Bounded poll of a non-child pid; a pidfd wait would be nicer.
            tokio::time::sleep(EXIT_POLL).await;
        }
    }

    /// Atomic `hibernated → resuming` reservation then resume; concurrent wakes launch one session.
    pub async fn wake(&self, key: &SessionKey) -> Result<WakeOutcome, HibernationError> {
        self.wake_attempt(key, Waking::Wake).await
    }

    /// A restart's relaunch of its retired source: the reservation is fenced on the restart's `origin` and its still-held `claim`, never on whatever turn is current.
    pub async fn relaunch_retired(
        &self,
        key: &SessionKey,
        claim: &store::OutboxClaim,
        origin: TurnFence,
    ) -> Result<WakeOutcome, HibernationError> {
        let claim = claim.clone();
        self.wake_attempt(key, Waking::Relaunch { claim, origin })
            .await
    }

    async fn wake_attempt(
        &self,
        key: &SessionKey,
        waking: Waking,
    ) -> Result<WakeOutcome, HibernationError> {
        let adapter = self.adapter(key)?;
        if self.closed.load(Ordering::SeqCst) {
            return Err(HibernationError::ShuttingDown);
        }
        let target = key.clone();
        let reserved = store::write(&self.daemon, move |tx| {
            let handle = store::load(tx.sql, &target)?
                .ok_or_else(|| StoreError::NotFound(target.clone()))?;
            match handle.state {
                HandleState::Hibernated => {
                    let (turn, reserved) = match &waking {
                        Waking::Wake => (
                            store::turn_fence(tx, &target.agent_id),
                            store::reserve_resume(tx, &target, handle.fence(), false),
                        ),
                        Waking::Relaunch { claim, origin } => (
                            *origin,
                            store::reserve_relaunch(tx, &target, handle.fence(), *origin, claim),
                        ),
                    };
                    match reserved {
                        Ok(reserved) => Ok(Ok((reserved, turn))),
                        Err(StoreError::Blocked(block)) => Ok(Err(WakeOutcome::blocked(block))),
                        Err(error) => Err(error),
                    }
                }
                HandleState::Warm => Ok(Err(WakeOutcome::AlreadyWarm)),
                other => Ok(Err(WakeOutcome::NotWakeable(other))),
            }
        })
        .await?;
        let (handle, turn) = match reserved {
            Ok(reserved) => reserved,
            Err(outcome) => return Ok(outcome),
        };
        let session_gen = handle.session_gen;
        let outcome = self.launch_reserved(&adapter, key, handle, turn).await;
        match &outcome {
            Ok(WakeOutcome::Resumed { .. }) => {
                self.refusals.lock().remove(key);
            }
            Err(error) => {
                if let Some(refused) = is_permanent_refusal(error) {
                    self.refusals.lock().insert(
                        key.clone(),
                        Refusal {
                            session_gen,
                            turn,
                            reason: refused.shown(&key.harness_key),
                        },
                    );
                }
            }
            Ok(_) => {}
        }
        outcome
    }

    /// The parked refusal of `key`, if the session is still at the generation and turn it was refused at.
    fn refused(&self, handle: &SessionHandle, turn: TurnFence) -> Option<DispatchBlock> {
        let refusals = self.refusals.lock();
        let refusal = refusals.get(&handle.key)?;
        (refusal.session_gen == handle.session_gen && refusal.turn == turn).then(|| {
            DispatchBlock::ResumeRefused {
                reason: refusal.reason.clone(),
            }
        })
    }

    /// Reads the dispatch check with the cold session's row, so a parked refusal can answer without a wake.
    async fn cold_check(
        &self,
        agent_id: &str,
    ) -> Result<(DispatchCheck, TurnFence, Option<DispatchBlock>), StoreError> {
        let agent = agent_id.to_owned();
        let (check, turn, cold) = store::write(&self.daemon, move |tx| {
            let check = store::check_dispatch(tx, &agent);
            let cold = match &check {
                DispatchCheck::Cold(key) => store::load(tx.sql, key)?,
                _ => None,
            };
            Ok((check, store::turn_fence(tx, &agent), cold))
        })
        .await?;
        let refused = cold.and_then(|handle| self.refused(&handle, turn));
        Ok((check, turn, refused))
    }

    /// `launch_fresh` as a supervised task drain awaits (or fences past its deadline); dropping the returned future never cancels the launch.
    pub fn launch_fresh_supervised(
        self: &Arc<Self>,
        key: SessionKey,
        turn: TurnFence,
    ) -> impl std::future::Future<Output = Result<WakeOutcome, HibernationError>> + Send + 'static
    {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        let admitted = {
            let mut resumes = self.resumes.lock();
            resumes.retain(|_, task| !task.is_finished());
            if self.closed.load(Ordering::SeqCst) {
                Err(HibernationError::ShuttingDown)
            } else if resumes.contains_key(&key) {
                Ok(false)
            } else {
                let (me, target) = (Arc::clone(self), key.clone());
                resumes.insert(
                    key,
                    tokio::spawn(async move {
                        let _ = sender.send(me.launch_fresh(&target, turn).await);
                    }),
                );
                Ok(true)
            }
        };
        async move {
            match admitted? {
                false => Ok(WakeOutcome::Superseded(DispatchBlock::FenceMoved)),
                true => receiver.await.unwrap_or_else(|_| {
                    Err(
                        StoreError::Writer("fresh launch task ended without a result".into())
                            .into(),
                    )
                }),
            }
        }
    }

    /// The last gate before a turn reaches `key`'s runtime: dispatch admission plus `store::revalidate_delivery`.
    pub async fn revalidate_delivery(
        &self,
        auth: &store::DispatchAuthorization,
        key: &SessionKey,
        session_gen: i64,
        launch: &SessionLaunch,
    ) -> Result<(), DispatchBlock> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(DispatchBlock::ShuttingDown);
        }
        let (auth, key, launch) = (auth.clone(), key.clone(), launch.clone());
        store::write(&self.daemon, move |tx| {
            Ok(store::revalidate_delivery(
                tx,
                &auth,
                &key,
                session_gen,
                &launch,
            ))
        })
        .await
        .unwrap_or_else(|error| {
            Err(DispatchBlock::ResumeFailed {
                reason: error.to_string(),
            })
        })
    }

    /// First launch of the live pin's `key`, persisted (`resuming`/`pre_spawn` with its binding) before the spawn, then driven like a resume.
    pub async fn launch_fresh(
        &self,
        key: &SessionKey,
        turn: TurnFence,
    ) -> Result<WakeOutcome, HibernationError> {
        let adapter = self.adapter(key)?;
        if self.closed.load(Ordering::SeqCst) {
            return Err(HibernationError::ShuttingDown);
        }
        // Reserved before `prepare` may start a shared host, so a concurrent grant already sees a launch in flight.
        let binding = SessionBinding::fresh(Prepared {
            control_channel_uri: None,
        });
        let target = key.clone();
        let reserved = match store::write(&self.daemon, move |tx| {
            store::reserve_fresh(tx, &target, &binding, turn)
        })
        .await
        {
            Ok(reserved) => reserved,
            Err(StoreError::Blocked(block)) => return Ok(WakeOutcome::blocked(block)),
            Err(error) => return Err(error.into()),
        };
        self.launch_reserved(&adapter, key, reserved, turn).await
    }

    /// Drives a `pre_spawn` reservation through `spawning`, the recorded launch and `warm`, one commit each.
    async fn launch_reserved(
        &self,
        adapter: &Arc<dyn RuntimeAdapter>,
        key: &SessionKey,
        reserved: SessionHandle,
        turn: TurnFence,
    ) -> Result<WakeOutcome, HibernationError> {
        let outcome = self.launch_once(adapter, key, reserved, turn).await;
        self.note_launch(key, &outcome);
        self.transitioned(key);
        outcome
    }

    /// The spec, prepared runtime and launch contract for a launch of `key`. `prepare` may start a shared host, so it
    /// runs only past `resume_fence` and after a launch that cannot keep its tree in a scope durably uncovered it.
    async fn ready_launch(
        &self,
        adapter: &Arc<dyn RuntimeAdapter>,
        key: &SessionKey,
    ) -> Result<(LaunchSpec, Prepared, LaunchContract), Unready> {
        let (agent, contract) = (key.agent_id.clone(), adapter.launch_contract());
        let fenced = store::write(&self.daemon, move |tx| {
            let fence = store::resume_fence(tx, &agent);
            if fence.is_none() && contract != LaunchContract::Contained {
                cgroup::uncover_agent(tx, &agent);
            }
            Ok(fence)
        })
        .await
        .map_err(|error| Unready::Failed(error.into()))?;
        if let Some(fence) = fenced {
            return Err(Unready::Fenced(fence));
        }
        let spec = match &self.launch_specs {
            Some(source) => self
                .daemon
                .read(|state| source.launch_spec(state, key))
                .map_err(|error| {
                    Unready::Failed(
                        PoolError::LaunchRefused(format!("launch spec: {error}")).into(),
                    )
                })?,
            None => {
                return Err(Unready::Failed(
                    PoolError::LaunchRefused("no launch spec source configured".into()).into(),
                ));
            }
        };
        let prepared = adapter
            .prepare(key, &spec)
            .await
            .map_err(|error| Unready::Failed(error.into()))?;
        Ok((spec, prepared, contract))
    }

    async fn launch_once(
        &self,
        adapter: &Arc<dyn RuntimeAdapter>,
        key: &SessionKey,
        reserved: SessionHandle,
        turn: TurnFence,
    ) -> Result<WakeOutcome, HibernationError> {
        self.resume_step(ResumeStep::Reserved);
        let reserved_fence = reserved.fence();
        let (spec, prepared, contract) = match self.ready_launch(adapter, key).await {
            Ok(readied) => readied,
            Err(Unready::Fenced(fence)) => {
                let target = key.clone();
                store::write(&self.daemon, move |tx| {
                    store::cancel_reservation(tx, &target, reserved_fence)
                })
                .await?;
                return Ok(WakeOutcome::Fenced(fence));
            }
            // A shared host that may still run is kept by the hold, or the next Send would start a second one.
            Err(Unready::Failed(HibernationError::Pool(error @ PoolError::MayStillRun(_)))) => {
                let (target, held) = (key.clone(), error.clone());
                store::write(&self.daemon, move |tx| {
                    hold_and_report(tx, &target, reserved_fence, &held)
                })
                .await?;
                return Err(error.into());
            }
            Err(Unready::Failed(error)) => {
                let target = key.clone();
                store::write(&self.daemon, move |tx| {
                    store::revert_unstarted(tx, &target, reserved_fence)
                })
                .await?;
                return Err(self.bounded_retry(key, error));
            }
        };
        let (target, closed) = (key.clone(), Arc::clone(&self.closed));
        let authority = self
            .token_authority
            .clone()
            .filter(|_| adapter.seals_agent_bearer());
        let uri = prepared.control_channel_uri;
        let scopes = Arc::clone(&self.scopes);
        let decided = store::write(&self.daemon, move |tx| {
            if closed.load(Ordering::SeqCst) {
                let reverted = store::cancel_reservation(tx, &target, reserved_fence)?;
                return Ok((
                    store::Spawn::Cancelled(reverted, DispatchBlock::ShuttingDown),
                    None,
                    None,
                ));
            }
            let decided = store::mark_spawning(tx, &target, reserved_fence, turn, uri.as_deref())?;
            let bearer = match (&decided, &authority) {
                (store::Spawn::Authorized(_), Some(authority)) => {
                    Some(mint_launch_bearer(authority, tx, &target, turn)?)
                }
                _ => None,
            };
            let join = match &decided {
                store::Spawn::Authorized(spawning) => {
                    spawning.resume_attempt_id.as_deref().and_then(|attempt| {
                        authorize_scope(tx, scopes.as_ref(), &target.agent_id, attempt, contract)
                    })
                }
                store::Spawn::Cancelled(..) => None,
            };
            Ok((decided, bearer, join))
        })
        .await;
        let (decided, bearer, join) = match decided {
            Ok(decided) => decided,
            Err(StoreError::Effect(reason)) if reason.starts_with(BEARER_MINT_FAILED) => {
                let target = key.clone();
                store::write(&self.daemon, move |tx| {
                    store::revert_unstarted(tx, &target, reserved_fence)
                })
                .await?;
                return Err(PoolError::LaunchRefused(reason).into());
            }
            Err(error) => return Err(error.into()),
        };
        let spawning = match decided {
            store::Spawn::Authorized(spawning) => spawning,
            store::Spawn::Cancelled(_, block) => return Ok(WakeOutcome::blocked(block)),
        };
        let token_id = bearer.as_ref().map(|minted| minted.token_id.clone());
        let mut spec = spec;
        if let Some(minted) = &bearer {
            spec.env
                .insert(ENV_AGENT_TOKEN.to_owned(), minted.bearer().to_owned());
        }
        drop(bearer);
        spec.scope_join = join.clone();
        self.resume_step(ResumeStep::Spawning);
        let fence = spawning.fence();
        let Some(binding) = spawning.binding() else {
            let (target, attempt) = (key.clone(), spawning.resume_attempt_id.clone());
            let held = store::write(&self.daemon, move |tx| {
                if let Some(attempt) = &attempt {
                    cgroup::invalidate(tx, attempt);
                }
                store::hold_for_recovery(tx, &target, fence)
            })
            .await;
            self.revoke_unstarted_token(token_id.as_deref()).await;
            held?;
            return Err(StoreError::Corrupt(format!("{key:?}: spawning without a binding")).into());
        };
        let attempt = binding.resume_attempt_id.clone();
        if reserved.external_session_id.is_some() && spawning.external_session_id.is_none() {
            tracing::info!(?key, "discarding pre-clear native session before spawn");
        }
        let launched = match spawning.external_session_id.as_deref() {
            Some(external) => match adapter.resume(key, &spec, external, &binding).await {
                Err(PoolError::ResumeUnsupported(reason)) => {
                    tracing::info!(?key, %reason, "native resume unsupported; continuing via handoff");
                    let (target, closed) = (key.clone(), Arc::clone(&self.closed));
                    let (in_tx_token, in_tx_attempt) = (token_id.clone(), attempt.clone());
                    let fallback = store::write(&self.daemon, move |tx| {
                        let open = !closed.load(Ordering::SeqCst);
                        let fallback = store::resume_via_handoff(tx, &target, fence, turn, open)?;
                        if matches!(fallback, store::Spawn::Cancelled(..)) {
                            revoke_launch_bearer(tx, in_tx_token.as_deref())?;
                            cgroup::revert(tx, &in_tx_attempt);
                        }
                        Ok(fallback)
                    })
                    .await;
                    let fallback = match fallback {
                        Ok(fallback) => fallback,
                        Err(error) => {
                            self.revoke_unstarted_token(token_id.as_deref()).await;
                            return Err(error.into());
                        }
                    };
                    if let store::Spawn::Cancelled(_, block) = fallback {
                        return Ok(WakeOutcome::blocked(block));
                    }
                    adapter.spawn(key, &spec, &binding).await
                }
                resumed => resumed,
            },
            None => adapter.spawn(key, &spec, &binding).await,
        };
        let launch = match launched {
            Ok(launch) => launch,
            Err(error) => {
                let (unstarted, error) = classify(join.as_ref(), error);
                let (target, failed) = (key.clone(), error.clone());
                let (in_tx_token, in_tx_attempt) = (token_id.clone(), attempt.clone());
                let settled = store::write(&self.daemon, move |tx| match unstarted {
                    true => {
                        let reverted = store::revert_unstarted(tx, &target, fence)?;
                        revoke_launch_bearer(tx, in_tx_token.as_deref())?;
                        cgroup::revert(tx, &in_tx_attempt);
                        Ok(reverted)
                    }
                    false => {
                        cgroup::invalidate(tx, &in_tx_attempt);
                        hold_and_report(tx, &target, fence, &failed)
                    }
                })
                .await;
                if unstarted && settled.is_err() {
                    self.revoke_unstarted_token(token_id.as_deref()).await;
                }
                settled?;
                return Err(error.into());
            }
        };
        if let Err(error) = binding.check(adapter.runtime_class(), &launch) {
            return Err(self.hold_rejected_launch(key, fence, &attempt, error).await);
        }
        let (target, recorded, in_tx_attempt) = (key.clone(), launch.clone(), attempt.clone());
        let issued = match store::write(&self.daemon, move |tx| {
            register_launch(tx, &target, fence, &recorded, &in_tx_attempt, join.as_ref())
        })
        .await
        {
            Ok(issued) => issued,
            Err(error) => {
                return Err(self
                    .abandon_launch(adapter, key, fence, &attempt, &launch, error.into())
                    .await);
            }
        };
        self.resume_step(ResumeStep::LaunchRecorded);
        let (target, committed, now_ms) = (key.clone(), launch.clone(), self.now_ms());
        let minted_pin = token_id.as_ref().map(|_| turn.pin_gen);
        match store::write(&self.daemon, move |tx| {
            if minted_pin
                .is_some_and(|minted| store::turn_fence(tx, &target.agent_id).pin_gen != minted)
            {
                return Ok(None);
            }
            if issued.is_some_and(|id| !cgroup::authorized(tx.state(), &id)) {
                return Err(authorization_voided());
            }
            store::commit_resumed(tx, &target, fence, &committed, now_ms).map(Some)
        })
        .await
        {
            Ok(Some(handle)) => {
                self.committed_warm();
                Ok(WakeOutcome::Resumed {
                    launch,
                    session_gen: handle.session_gen,
                })
            }
            Ok(None) => {
                self.relaunch_stale(adapter, key, fence, &attempt, &launch, token_id.as_deref())
                    .await
            }
            Err(error) => Err(self
                .abandon_launch(adapter, key, fence, &attempt, &launch, error.into())
                .await),
        }
    }

    /// A launch whose bearer was minted at a pin generation that moved before it could publish warm: stop it, revoke the
    /// bearer and return the session to its cold state so the dispatch gate relaunches it with a bearer of the current pin.
    async fn relaunch_stale(
        &self,
        adapter: &Arc<dyn RuntimeAdapter>,
        key: &SessionKey,
        fence: store::Fence,
        attempt: &str,
        launch: &SessionLaunch,
        token_id: Option<&str>,
    ) -> Result<WakeOutcome, HibernationError> {
        let target = key.clone();
        let process = store::write(&self.daemon, move |tx| {
            Ok(store::session_process(tx, &target))
        })
        .await?;
        if let Err(error) = self
            .stop_runtime(adapter.as_ref(), launch, process.as_ref())
            .await
        {
            // Exit is unconfirmed: the handle keeps the launch's identity in RecoveryHold; its stale bearer is dead either way.
            self.revoke_unstarted_token(token_id).await;
            return Err(self
                .abandon_launch(adapter, key, fence, attempt, launch, error)
                .await);
        }
        let (target, token) = (key.clone(), token_id.map(str::to_owned));
        let attempt = attempt.to_owned();
        let reverted = store::write(&self.daemon, move |tx| {
            let reverted = store::revert_unstarted(tx, &target, fence)?;
            revoke_launch_bearer(tx, token.as_deref())?;
            cgroup::revert(tx, &attempt);
            Ok(reverted)
        })
        .await;
        if reverted.is_err() {
            self.revoke_unstarted_token(token_id).await;
        }
        self.transitioned(key);
        reverted?;
        Ok(WakeOutcome::Superseded(DispatchBlock::FenceMoved))
    }

    /// Revokes a bearer whose launch is proven never started, on its own commit: a moved fence must not leave the row live.
    async fn revoke_unstarted_token(&self, token_id: Option<&str>) {
        let Some(token_id) = token_id.map(str::to_owned) else {
            return;
        };
        let revoked = store::write(&self.daemon, {
            let token_id = token_id.clone();
            move |tx| revoke_launch_bearer(tx, Some(&token_id))
        })
        .await;
        if let Err(error) = revoked {
            tracing::warn!(%token_id, %error, "could not revoke the bearer of an unstarted launch");
        }
    }

    /// A launch that failed `SessionBinding::check` names identities nobody verified: hold under the expected binding and act on none of them.
    async fn hold_rejected_launch(
        &self,
        key: &SessionKey,
        fence: store::Fence,
        attempt: &str,
        error: PoolError,
    ) -> HibernationError {
        tracing::warn!(?key, %error, "launch rejected by its binding; held for reconciliation");
        let (target, attempt, rejected) = (key.clone(), attempt.to_owned(), error.clone());
        if let Err(hold) = store::write(&self.daemon, move |tx| {
            cgroup::invalidate(tx, &attempt);
            hold_and_report(tx, &target, fence, &rejected)
        })
        .await
        {
            tracing::warn!(?key, %hold, "could not hold a rejected launch");
        }
        self.transitioned(key);
        error.into()
    }

    /// Terminates a verified launch that could not be committed and holds the handle with its identity.
    async fn abandon_launch(
        &self,
        adapter: &Arc<dyn RuntimeAdapter>,
        key: &SessionKey,
        fence: store::Fence,
        attempt: &str,
        launch: &SessionLaunch,
        error: HibernationError,
    ) -> HibernationError {
        let (target, attempt, recorded) = (key.clone(), attempt.to_owned(), launch.clone());
        let reason = shown(key, &error);
        let held = store::write(&self.daemon, move |tx| {
            cgroup::invalidate(tx, &attempt);
            if store::load(tx.sql, &target)?.is_some_and(|row| row.fence() == fence) {
                store::hold_for_recovery(tx, &target, fence)?;
                report_hold(tx, &target, &reason)?;
            }
            store::record_held_launch(tx, &target, fence.session_gen, &attempt, &recorded)
        })
        .await;
        match held {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                ?key,
                "uncommitted launch outran its hold; identity not recorded"
            ),
            Err(hold) => {
                tracing::warn!(?key, %hold, "could not hold an uncommitted launch for recovery")
            }
        }
        self.transitioned(key);
        if let Err(terminate) = adapter.terminate(launch).await {
            tracing::warn!(?key, %terminate, "could not terminate an uncommitted launch");
        }
        error
    }

    /// Settles every non-hibernated handle found at boot, never adopting by PID alone; everything that can reconnect to a surviving host runs before anything that can launch one.
    pub async fn reconcile_on_boot(
        &self,
    ) -> Result<Vec<(SessionKey, Reconciled)>, HibernationError> {
        let in_process: std::collections::BTreeSet<String> = self
            .adapters
            .iter()
            .filter(|(_, adapter)| adapter.runtime_class() == RuntimeClass::InProcess)
            .map(|(harness_key, _)| harness_key.clone())
            .collect();
        let fresh_boot = self.fresh_boot();
        let instance = self.instance().to_owned();
        let boot_id = self.current_boot_id();
        let gone = self.instance_gone();
        store::write(&self.daemon, move |tx| {
            store::record_boot_absence(
                tx,
                &in_process,
                &instance,
                &gone,
                fresh_boot,
                boot_id.as_deref(),
            );
            Ok(())
        })
        .await?;
        let mut outcomes = self.reconcile_warm().await?;
        let pending = store::write(&self.daemon, |tx| {
            let mut handles = store::list(tx.sql, Some(HandleState::Hibernating))?;
            handles.extend(store::list(tx.sql, Some(HandleState::Resuming))?);
            handles.extend(store::list(tx.sql, Some(HandleState::RecoveryHold))?);
            Ok(handles
                .into_iter()
                .map(|handle| {
                    let process = store::session_process(tx, &handle.key);
                    (handle, process)
                })
                .collect::<Vec<_>>())
        })
        .await?;
        let (launching, settling): (Vec<_>, Vec<_>) =
            pending.into_iter().partition(|(handle, process)| {
                handle.state == HandleState::Hibernating
                    || (handle.state == HandleState::Resuming
                        && handle.launch_marker == LaunchMarker::PreSpawn
                        && process.is_none())
            });
        for (handle, process) in settling.into_iter().chain(launching) {
            if outcomes.iter().any(|(settled, _)| *settled == handle.key) {
                continue;
            }
            let key = handle.key.clone();
            let reconciled = match handle.state {
                HandleState::Hibernating => self.reconcile_hibernating(handle, process).await,
                HandleState::RecoveryHold => {
                    self.reconcile_held(handle, process, HeldPass::Boot).await
                }
                _ => self.reconcile_resuming(handle, process).await,
            };
            let outcome = self.isolate_unreadable(&key, reconciled).await?;
            self.transitioned(&key);
            outcomes.push((key, outcome));
        }
        Ok(outcomes)
    }

    /// Boot phase one for warm rows: shared-host sessions reconnect and verify, sessions whose runtime died with akortd are released.
    async fn reconcile_warm(&self) -> Result<Vec<(SessionKey, Reconciled)>, HibernationError> {
        let warm = store::write(&self.daemon, |tx| {
            let handles = store::list(tx.sql, Some(HandleState::Warm))?;
            Ok(handles
                .into_iter()
                .map(|handle| {
                    let process = store::session_process(tx, &handle.key);
                    let open = store::open_attempt_on(tx, &handle);
                    (handle, process, open)
                })
                .collect::<Vec<_>>())
        })
        .await?;
        let mut outcomes = Vec::new();
        for (handle, process, open) in warm {
            let Ok(adapter) = self.adapter(&handle.key) else {
                continue;
            };
            let key = handle.key.clone();
            let reconnectable = adapter.reconnectable() && handle.control_channel_uri.is_some();
            let reconciled = match (open, adapter.runtime_class()) {
                (Some(attempt), _) if is_acknowledged_seed(&attempt) => {
                    self.seed_after_ack(handle, adapter, process, attempt).await
                }
                (Some(attempt), _)
                    if reconnectable && matches!(attempt.phase, AttemptPhase::Accepted { .. }) =>
                {
                    match self
                        .reattach_and_track(&handle, adapter.as_ref(), &attempt)
                        .await
                    {
                        TrackAttempt::Tracked => Ok(Reconciled::AttemptTracked),
                        TrackAttempt::Hold | TrackAttempt::Refused(_) => {
                            self.hold(key.clone(), handle.fence()).await
                        }
                    }
                }
                // An attempt open with no settle (Reserved, non-reconnectable, or quarantined) is never released or resumed.
                (Some(_), _) => self.hold(key.clone(), handle.fence()).await,
                (None, RuntimeClass::Multiplexed) if handle.control_channel_uri.is_none() => {
                    continue;
                }
                (None, RuntimeClass::Multiplexed) => self.reattach_warm(handle, adapter).await,
                (None, RuntimeClass::PerSessionSubprocess) if reconnectable => {
                    match self.reattach_verified(&handle, adapter.as_ref()).await {
                        Ok(_) => Ok(Reconciled::WarmReattached),
                        Err(_) => self.release_dead_warm(handle, adapter, process).await,
                    }
                }
                (None, RuntimeClass::PerSessionSubprocess | RuntimeClass::InProcess) => {
                    self.release_dead_warm(handle, adapter, process).await
                }
            };
            let outcome = self.isolate_unreadable(&key, reconciled).await?;
            self.transitioned(&key);
            outcomes.push((key, outcome));
        }
        Ok(outcomes)
    }

    /// A warm shared-host session is kept only if the live host verifies its binding; otherwise it is held, never respawned.
    async fn reattach_warm(
        &self,
        handle: SessionHandle,
        adapter: Arc<dyn RuntimeAdapter>,
    ) -> Result<Reconciled, HibernationError> {
        let (key, fence) = (handle.key.clone(), handle.fence());
        match self.reattach_verified(&handle, adapter.as_ref()).await {
            Ok(_) => Ok(Reconciled::WarmReattached),
            Err(_) => self.hold(key, fence).await,
        }
    }

    /// Reattaches `handle`'s exact binding on the live host; a reattach naming another generation or session is `Mismatch`.
    pub(crate) async fn reattach_verified(
        &self,
        handle: &SessionHandle,
        adapter: &dyn RuntimeAdapter,
    ) -> Result<Reattached, ReattachRefused> {
        let binding = handle.binding().ok_or(ReattachRefused::Mismatch)?;
        let reattached = adapter.reattach(&handle.key, &binding).await?;
        let verified = reattached.session_gen == handle.session_gen
            && handle
                .external_session_id
                .as_ref()
                .is_none_or(|external| *external == reattached.launch.external_session_id)
            && binding
                .check(adapter.runtime_class(), &reattached.launch)
                .is_ok();
        match verified {
            true => Ok(reattached),
            false => Err(ReattachRefused::Mismatch),
        }
    }

    /// The one proof that a session's runtime is gone, by runtime class. Read-only: a subprocess by procfs, an in-process
    /// runtime only as lost with the previous daemon at a fresh boot, a shared host never (no provider call). The Owner's
    /// pass may act, each act only after its claim re-reads current: a subprocess is fenced and awaited, an in-process
    /// runtime terminated by its adapter, a shared-host binding proven durably unbound (`Absent`) or verified and terminated.
    async fn runtime_liveness(
        &self,
        adapter: &dyn RuntimeAdapter,
        handle: &SessionHandle,
        process: Option<&v1::OwnedProcess>,
        authority: Authority,
    ) -> RuntimeLiveness {
        let exited = |exit: Exit| match exit {
            Exit::Confirmed => RuntimeLiveness::Gone,
            Exit::Alive => RuntimeLiveness::Live,
            Exit::Unknown => RuntimeLiveness::Unknown,
        };
        let terminated = |outcome: Result<TerminateOutcome, PoolError>| match outcome {
            Ok(TerminateOutcome::NotRunning | TerminateOutcome::Unbound) => RuntimeLiveness::Gone,
            Ok(TerminateOutcome::Signaled | TerminateOutcome::SignaledLeaderOnly) | Err(_) => {
                RuntimeLiveness::Unknown
            }
        };
        // A shared host names a process only on the hold of a launch that never got ready: that process is the runtime.
        let class = match (adapter.runtime_class(), process) {
            (RuntimeClass::Multiplexed, Some(_)) => RuntimeClass::PerSessionSubprocess,
            (class, _) => class,
        };
        match (class, authority) {
            (RuntimeClass::PerSessionSubprocess, Authority::ReadOnly { .. }) => {
                exited(self.exit_now(process))
            }
            (RuntimeClass::PerSessionSubprocess, Authority::Owner(claim)) => {
                exited(match self.exit_now(process) {
                    Exit::Alive
                        if self.owner_may_act(&handle.key, claim).await
                            && self.fence_orphan(handle, process) =>
                    {
                        self.await_exit(process).await
                    }
                    exit => exit,
                })
            }
            (RuntimeClass::InProcess, Authority::ReadOnly { fresh_boot: true }) => {
                RuntimeLiveness::Gone
            }
            (RuntimeClass::InProcess, Authority::ReadOnly { fresh_boot: false }) => {
                RuntimeLiveness::Unknown
            }
            (RuntimeClass::InProcess, Authority::Owner(claim)) => {
                if claim.process_exit_proven {
                    return RuntimeLiveness::Gone;
                }
                if !self.owner_may_act(&handle.key, claim).await {
                    return RuntimeLiveness::Unknown;
                }
                let launch = store::launch_of(handle, process);
                // Only termination by the adapter owning the held attempt's exact generation and binding proves it
                // stopped: a replacement adapter's `NotRunning`, or `Unbound` for another generation/token, never proves exit.
                match adapter.terminate(&launch).await {
                    Ok(TerminateOutcome::Unbound) if claim.binding_matches_attempt => {
                        RuntimeLiveness::Gone
                    }
                    Ok(TerminateOutcome::Signaled) if claim.gen_matches_attempt => {
                        if !self.owner_may_act(&handle.key, claim).await {
                            return RuntimeLiveness::Unknown;
                        }
                        terminated(adapter.terminate(&launch).await)
                    }
                    Ok(TerminateOutcome::NotRunning) if claim.idle_boot_gone => {
                        RuntimeLiveness::Gone
                    }
                    Ok(
                        TerminateOutcome::Unbound
                        | TerminateOutcome::Signaled
                        | TerminateOutcome::NotRunning
                        | TerminateOutcome::SignaledLeaderOnly,
                    )
                    | Err(_) => RuntimeLiveness::Unknown,
                }
            }
            (RuntimeClass::Multiplexed, Authority::ReadOnly { .. }) => RuntimeLiveness::Unknown,
            (RuntimeClass::Multiplexed, Authority::Owner(claim)) => {
                match self.reattach_verified(handle, adapter).await {
                    Ok(reattached) if self.owner_may_act(&handle.key, claim).await => {
                        terminated(adapter.terminate(&reattached.launch).await)
                    }
                    Err(ReattachRefused::Mismatch)
                        if self.owner_may_act(&handle.key, claim).await =>
                    {
                        terminated(self.retire_mismatched(adapter.adapter_key(), handle).await)
                    }
                    Err(ReattachRefused::Absent) => RuntimeLiveness::Gone,
                    _ => RuntimeLiveness::Unknown,
                }
            }
        }
    }

    /// Whether `claim` still authorizes an irreversible act on `key`, read in its own tx immediately before the act.
    async fn owner_may_act(&self, key: &SessionKey, claim: OwnerClaim) -> bool {
        let target = key.clone();
        store::write(&self.daemon, move |tx| {
            owner_claim_current(tx, &target, claim)
        })
        .await
        .unwrap_or(false)
    }

    /// Reattaches a live session and resumes terminal tracking for an acknowledged attempt in the ledger.
    async fn reattach_and_track(
        &self,
        handle: &SessionHandle,
        adapter: &dyn RuntimeAdapter,
        attempt: &ActiveAttempt,
    ) -> TrackAttempt {
        let reattached = match self.reattach_verified(handle, adapter).await {
            Ok(reattached) => reattached,
            Err(refused) => return TrackAttempt::Refused(refused),
        };
        let Some(ledger) = &self.ledger else {
            return TrackAttempt::Hold;
        };
        let turn = turn_of(attempt);
        // Registered before adoption: a terminal callback for an unknown attempt is dropped, leaving the turn open forever.
        ledger.expect(&handle.key.agent_id, &turn, attempt.pin_generation);
        ledger.started(&turn.intent_key).await;
        match adapter
            .resume_tracking(&reattached.launch, &turn, provider_turn_id_of(attempt))
            .await
        {
            Ok(()) => TrackAttempt::Tracked,
            Err(_) => {
                ledger.forget(&turn.intent_key);
                TrackAttempt::Hold
            }
        }
    }

    /// #5: an acknowledged seed resumes terminal tracking on its live session, settles as interrupted once its runtime is proven gone, else holds with the turn open.
    async fn seed_after_ack(
        &self,
        handle: SessionHandle,
        adapter: Arc<dyn RuntimeAdapter>,
        process: Option<v1::OwnedProcess>,
        attempt: ActiveAttempt,
    ) -> Result<Reconciled, HibernationError> {
        let (key, fence) = (handle.key.clone(), handle.fence());
        let runtime_class = adapter.runtime_class();
        let reattach_refused = if adapter.reconnectable() && handle.control_channel_uri.is_some() {
            match self
                .reattach_and_track(&handle, adapter.as_ref(), &attempt)
                .await
            {
                TrackAttempt::Tracked => return Ok(Reconciled::SeedTracked),
                TrackAttempt::Hold => return self.hold(key, fence).await,
                TrackAttempt::Refused(refused) => Some(refused),
            }
        } else {
            None
        };
        let gone = match runtime_class {
            RuntimeClass::Multiplexed => matches!(reattach_refused, Some(ReattachRefused::Absent)),
            RuntimeClass::InProcess => {
                let agent_id = key.agent_id.clone();
                let instance = self.instance().to_owned();
                let expected = attempt.clone();
                store::write(&self.daemon, move |tx| {
                    Ok(
                        store::boot_absent_attempt(tx, &agent_id, &instance).as_ref()
                            == Some(&expected),
                    )
                })
                .await
                .unwrap_or(false)
            }
            RuntimeClass::PerSessionSubprocess => {
                self.runtime_liveness(adapter.as_ref(), &handle, process.as_ref(), self.boot())
                    .await
                    == RuntimeLiveness::Gone
            }
        };
        if !gone {
            return self.hold(key, fence).await;
        }
        let via_handoff = runtime_class == RuntimeClass::InProcess;
        let observation_id = Self::observation_id(&handle);
        let target = key.clone();
        let instance = self.instance().to_owned();
        let expected_handle = handle.clone();
        let expected_process = process;
        let settled = store::write(&self.daemon, move |tx| {
            if store::load(tx.sql, &target)?.is_none_or(|row| row.fence() != fence)
                || store::open_attempt_on(tx, &expected_handle).as_ref() != Some(&attempt)
            {
                return Ok(false);
            }
            // Check absence read-only before effect attribution so an `Ok(false)` hold never consumes `boot_absence`.
            if runtime_class == RuntimeClass::InProcess
                && store::boot_absent_attempt(tx, &target.agent_id, &instance).as_ref()
                    != Some(&attempt)
            {
                return Ok(false);
            }
            if runtime_class == RuntimeClass::PerSessionSubprocess
                && store::session_process(tx, &target) != expected_process
            {
                return Ok(false);
            }
            if store::settle_interrupted_effects(tx, &target, &observation_id)?.is_none() {
                return Ok(false);
            }
            crate::mission::settle_turn(
                tx,
                &target.agent_id,
                &attempt.turn_id,
                attempt.turn_generation,
                attempt.pin_generation,
            )
            .map_err(|rejection| StoreError::Effect(format!("seed settle: {rejection:?}")))?;
            store::release_warm(tx, &target, fence, via_handoff)?;
            if runtime_class == RuntimeClass::InProcess
                && !store::take_boot_absence(tx, &target.agent_id, &attempt, &instance)
            {
                return Err(StoreError::Corrupt(
                    "seed boot absence proof vanished before commit".into(),
                ));
            }
            if let Some(meta) = tx.internal().agents.get_mut(&target.agent_id)
                && meta
                    .active_attempt
                    .as_ref()
                    .is_some_and(|open| open.intent_key == attempt.intent_key)
            {
                meta.active_attempt = None;
            }
            Ok(true)
        })
        .await;
        match settled {
            Ok(true) => Ok(Reconciled::SeedSettledInterrupted),
            Ok(false) => self.hold(key, fence).await,
            Err(error) => {
                tracing::warn!(?key, %error, "seed settle at boot failed; held with the turn open");
                self.hold(key, fence).await
            }
        }
    }

    /// A subprocess or in-process runtime did not survive akortd: prove exit, settle its claims, then `hibernated` (in-process via a transcript handoff).
    async fn release_dead_warm(
        &self,
        handle: SessionHandle,
        adapter: Arc<dyn RuntimeAdapter>,
        process: Option<v1::OwnedProcess>,
    ) -> Result<Reconciled, HibernationError> {
        let liveness = self
            .runtime_liveness(adapter.as_ref(), &handle, process.as_ref(), self.boot())
            .await;
        let via_handoff = adapter.runtime_class() == RuntimeClass::InProcess;
        let (key, fence) = (handle.key.clone(), handle.fence());
        let observation_id = Self::observation_id(&handle);
        store::write(&self.daemon, move |tx| {
            let settled = match liveness {
                RuntimeLiveness::Gone => {
                    store::settle_interrupted_effects(tx, &key, &observation_id)?
                }
                RuntimeLiveness::Live | RuntimeLiveness::Unknown => None,
            };
            if settled.is_none() {
                store::hold_for_recovery(tx, &key, fence)?;
                return Ok(Reconciled::RecoveryHold);
            }
            // A dead source of a current restart is retired, never left natively resumable at the target gen.
            if let Some(intent_key) = store::pending_retire_of(tx, &handle)? {
                store::commit_retired_on_boot(tx, &key, fence, &intent_key)?;
                return Ok(Reconciled::Retired);
            }
            store::release_warm(tx, &key, fence, via_handoff)?;
            Ok(match via_handoff {
                true => Reconciled::WarmReleasedViaHandoff,
                false => Reconciled::WarmReleased,
            })
        })
        .await
        .map_err(Into::into)
    }

    /// SIGTERMs a live recorded process through its verified `start_identity`; the Owner's claimed pass only.
    fn fence_orphan(&self, handle: &SessionHandle, process: Option<&v1::OwnedProcess>) -> bool {
        let launch = store::launch_of(handle, process);
        terminate_verified(self.host.as_ref(), &launch).is_ok()
    }

    fn observation_id(handle: &SessionHandle) -> String {
        let key = &handle.key;
        format!(
            "hibernation-reconcile:{}:{}:{}:{}:{}",
            key.agent_id, key.harness_key, key.provider_key, key.account_key, handle.process_gen
        )
    }

    /// `hibernated` only after confirmed exit, zero attributable claims and a hash-verified checkpoint.
    async fn reconcile_hibernating(
        &self,
        handle: SessionHandle,
        process: Option<v1::OwnedProcess>,
    ) -> Result<Reconciled, HibernationError> {
        if store::retiring_intent(&handle).is_some() {
            return self.finish_retire(handle, process, self.boot()).await;
        }
        let adapter = self.adapter(&handle.key)?;
        let liveness = self
            .runtime_liveness(adapter.as_ref(), &handle, process.as_ref(), self.boot())
            .await;
        let manifest = handle.checkpoint().native.and_then(|checkpoint_ref| {
            read_checkpoint(self.daemon.state_dir(), &checkpoint_ref)
                .ok()
                .filter(|manifest| manifest.matches(&handle))
                .map(|manifest| (checkpoint_ref, manifest.turn))
        });
        let (key, fence) = (handle.key.clone(), handle.fence());
        let observation_id = Self::observation_id(&handle);
        let decided = store::write(&self.daemon, move |tx| {
            let settled = match liveness {
                RuntimeLiveness::Gone => {
                    store::settle_interrupted_effects(tx, &key, &observation_id)?
                }
                RuntimeLiveness::Live | RuntimeLiveness::Unknown => None,
            };
            let Some((checkpoint_ref, turn)) =
                manifest.filter(|_| settled.as_ref().is_some_and(Vec::is_empty))
            else {
                store::hold_for_recovery(tx, &key, fence)?;
                return Ok(false);
            };
            // Boot never launches: a turn that moved past the checkpoint wakes it through dispatch after boot.
            match store::commit_hibernated(tx, &key, fence, &checkpoint_ref, turn) {
                Err(StoreError::TurnMoved { found, .. }) => {
                    store::commit_hibernated(tx, &key, fence, &checkpoint_ref, found)?
                }
                committed => committed?,
            };
            Ok(true)
        })
        .await?;
        Ok(match decided {
            true => Reconciled::Hibernated,
            false => Reconciled::RecoveryHold,
        })
    }

    async fn reconcile_resuming(
        &self,
        handle: SessionHandle,
        process: Option<v1::OwnedProcess>,
    ) -> Result<Reconciled, HibernationError> {
        let (key, fence) = (handle.key.clone(), handle.fence());
        // Boot only reads: an unstarted reservation reverts for dispatch to relaunch, anything else is held for the
        // Owner, never reattached (a reconnect may resume a provider thread), signalled or launched.
        if handle.launch_marker != LaunchMarker::PreSpawn || process.is_some() {
            return self.hold(key, fence).await;
        }
        let reverted = store::write(&self.daemon, move |tx| {
            store::revert_unstarted(tx, &key, fence)
        })
        .await?;
        Ok(match reverted.state {
            HandleState::Hibernated => Reconciled::LaunchReverted,
            HandleState::Closed => Reconciled::FreshLaunchReverted,
            _ => Reconciled::RecoveryHold,
        })
    }

    /// Releases a held session to `hibernated` once its runtime is proven gone and its claims settled. Boot and an
    /// exit-proven cancel only read, and leave a hold the Owner asked to recover to that request's cold path,
    /// [`Self::recover_cold`], even when a crash interrupted it after teardown.
    pub(crate) async fn reconcile_held(
        &self,
        handle: SessionHandle,
        process: Option<v1::OwnedProcess>,
        pass: HeldPass,
    ) -> Result<Reconciled, HibernationError> {
        let authority = match pass {
            HeldPass::OwnerRequested { hold_id } => {
                return self.recover_cold(handle, process, hold_id).await;
            }
            HeldPass::Boot => self.boot(),
            HeldPass::ExitProven => Authority::ReadOnly { fresh_boot: false },
        };
        let probe = handle.key.clone();
        if store::write(&self.daemon, move |tx| {
            Ok(store::owner_request_pending(tx, &probe))
        })
        .await?
        {
            return Ok(Reconciled::RecoveryHold);
        }
        if store::retiring_intent(&handle).is_some() {
            return self.finish_retire(handle, process, authority).await;
        }
        let adapter = self.adapter(&handle.key)?;
        let liveness = self
            .runtime_liveness(adapter.as_ref(), &handle, process.as_ref(), authority)
            .await;
        let checkpoint_ref = handle.checkpoint().native.filter(|checkpoint_ref| {
            read_checkpoint(self.daemon.state_dir(), checkpoint_ref)
                .is_ok_and(|manifest| manifest.same_session(&handle))
        });
        let (key, fence) = (handle.key.clone(), handle.fence());
        let observation_id = Self::observation_id(&handle);
        store::write(&self.daemon, move |tx| {
            if liveness != RuntimeLiveness::Gone
                || store::owner_request_pending(tx, &key)
                || store::open_attempt_on(tx, &handle).is_some()
                || store::settle_interrupted_effects(tx, &key, &observation_id)?.is_none()
            {
                return Ok(Reconciled::RecoveryHold);
            }
            Ok(match checkpoint_ref {
                Some(checkpoint_ref) => {
                    store::release_recovery(tx, &key, fence, &checkpoint_ref)?;
                    Reconciled::Released
                }
                None => {
                    store::release_with_handoff(tx, &key, fence)?;
                    Reconciled::ReleasedViaHandoff
                }
            })
        })
        .await
        .map_err(Into::into)
    }

    /// The Owner's recovery of hold instance `hold_id`, never a live release. The authorizing tx refuses while a turn
    /// may be open on the session and claims the request at a new epoch; the runtime is then proven gone (each
    /// terminate re-reads that claim first), and one tx that re-reads the claim and the row commits `hibernated` with
    /// native context discarded (or `Retired` for a current restart's source), consumes the request and reports.
    async fn recover_cold(
        &self,
        handle: SessionHandle,
        process: Option<v1::OwnedProcess>,
        hold_id: u64,
    ) -> Result<Reconciled, HibernationError> {
        let (key, fence) = (handle.key.clone(), handle.fence());
        let probe = key.clone();
        let instance = self.instance().to_owned();
        let fresh_boot = self.fresh_boot();
        let boot_id = self.current_boot_id();
        let gone = self.instance_gone();
        let claimed = store::write(&self.daemon, move |tx| {
            let Some(row) = store::load(tx.sql, &probe)? else {
                return Ok(None);
            };
            if row.fence() != fence {
                return Ok(None);
            }
            let settles =
                store::owner_settles_on(tx, &probe, &instance, &gone, boot_id.as_deref())?;
            let turn_open = store::turn_open_on(tx, &probe)?;
            if turn_open && settles.is_none() {
                return Ok(None);
            }
            let process_exit_proven = settles.as_ref().is_some_and(|s| s.process_exit_proven);
            let claimed_attempt = settles.as_ref().and_then(|s| s.attempt.clone());
            let gen_matches_attempt = claimed_attempt
                .as_ref()
                .is_none_or(|attempt| row.session_gen == attempt.session_gen);
            let binding_matches_attempt = claimed_attempt.as_ref().is_none_or(|attempt| {
                row.session_gen == attempt.session_gen
                    && !attempt.session_bind_token.is_empty()
                    && row.session_bind_token.as_deref()
                        == Some(attempt.session_bind_token.as_str())
            });
            let idle_boot_gone = !turn_open
                && store::idle_in_process_gone(
                    tx,
                    &probe.agent_id,
                    &instance,
                    &gone,
                    fresh_boot,
                    boot_id.as_deref(),
                );
            let epoch = crate::mission::claim_owner_recovery(tx, &probe, hold_id)
                .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))?;
            Ok(epoch.map(|epoch| {
                (
                    epoch,
                    process_exit_proven,
                    idle_boot_gone,
                    gen_matches_attempt,
                    binding_matches_attempt,
                    claimed_attempt,
                )
            }))
        })
        .await?;
        let Some((
            epoch,
            process_exit_proven,
            idle_boot_gone,
            gen_matches_attempt,
            binding_matches_attempt,
            claimed_attempt,
        )) = claimed
        else {
            return Ok(Reconciled::RecoveryHold);
        };
        let claim = OwnerClaim {
            hold_id,
            epoch,
            fence,
            process_exit_proven,
            idle_boot_gone,
            gen_matches_attempt,
            binding_matches_attempt,
        };
        let adapter = self.adapter(&key)?;
        let in_process = adapter.runtime_class() == RuntimeClass::InProcess;
        let liveness = self
            .runtime_liveness(
                adapter.as_ref(),
                &handle,
                process.as_ref(),
                Authority::Owner(claim),
            )
            .await;
        if liveness != RuntimeLiveness::Gone {
            tracing::warn!(
                ?key,
                ?liveness,
                "owner recovery kept the hold: runtime not proven gone"
            );
            return Ok(Reconciled::RecoveryHold);
        }
        let retiring = store::retiring_intent(&handle);
        let observation_id = Self::observation_id(&handle);
        let target = key.clone();
        let instance = self.instance().to_owned();
        let boot_id = self.current_boot_id();
        let gone = self.instance_gone();
        let decided = store::write(&self.daemon, move |tx| {
            if !owner_claim_current(tx, &target, claim)? {
                return Ok(None);
            }
            let settles =
                store::owner_settles_on(tx, &target, &instance, &gone, boot_id.as_deref())?;
            if (settles.is_none() && store::turn_open_on(tx, &target)?)
                || store::settle_interrupted_effects(tx, &target, &observation_id)?.is_none()
            {
                return Ok(None);
            }
            let settles = settles.unwrap_or(store::OwnerSettles {
                attempt: None,
                held_cancels: Vec::new(),
                process_exit_proven: false,
            });
            if in_process
                && !settles.process_exit_proven
                && let Some(attempt) = settles.attempt.as_ref()
                && claimed_attempt.as_ref() != Some(attempt)
            {
                return Ok(None);
            }
            for cancel in &settles.held_cancels {
                crate::mission::close_held_cancel_in_tx(tx, cancel).map_err(|rejection| {
                    StoreError::Effect(format!("cancel close: {rejection:?}"))
                })?;
            }
            // The runtime proven gone took this turn with it: it ends interrupted here, unless Stop already ended it.
            if let Some(attempt) = settles.attempt {
                store::take_boot_absence(tx, &target.agent_id, &attempt, &instance);
                if settles.held_cancels.is_empty() {
                    crate::mission::settle_turn(
                        tx,
                        &target.agent_id,
                        &attempt.turn_id,
                        attempt.turn_generation,
                        attempt.pin_generation,
                    )
                    .map_err(|rejection| {
                        StoreError::Effect(format!("turn settle: {rejection:?}"))
                    })?;
                }
                crate::restart::release_attempt_in_tx(tx, &target.agent_id, &attempt.intent_key);
            }
            let closed = store::close_unreadable_restarts(tx, &target.agent_id)?;
            let outcome = match retiring {
                Some(intent_key)
                    if !closed.contains(&intent_key)
                        && store::restart_still_current(tx, &target.agent_id, &intent_key)? =>
                {
                    store::commit_retired_on_boot(tx, &target, fence, &intent_key)?;
                    Reconciled::Retired
                }
                _ => {
                    store::release_with_handoff(tx, &target, fence)?;
                    Reconciled::ReleasedCold
                }
            };
            crate::mission::report_cold_recovery(tx, &target).map_err(|rejection| {
                StoreError::Effect(format!("recovery report: {rejection:?}"))
            })?;
            Ok(Some(outcome))
        })
        .await?;
        match decided {
            Some(outcome) => {
                self.transitioned(&key);
                Ok(outcome)
            }
            None => {
                tracing::warn!(
                    ?key,
                    "owner recovery kept the hold: request, row or effects moved"
                );
                Ok(Reconciled::RecoveryHold)
            }
        }
    }

    /// Completion of a `retire:` row: proven not running, then retired if its restart is still current (#4), else released keeping native context.
    async fn finish_retire(
        &self,
        handle: SessionHandle,
        process: Option<v1::OwnedProcess>,
        authority: Authority,
    ) -> Result<Reconciled, HibernationError> {
        let adapter = self.adapter(&handle.key)?;
        let (key, fence) = (handle.key.clone(), handle.fence());
        let intent_key = store::retiring_intent(&handle)
            .unwrap_or_default()
            .to_owned();
        let probe = handle.clone();
        let open = store::write(&self.daemon, move |tx| {
            Ok(store::open_attempt_on(tx, &probe))
        })
        .await?;
        let proven = open.is_none()
            && self
                .runtime_liveness(adapter.as_ref(), &handle, process.as_ref(), authority)
                .await
                == RuntimeLiveness::Gone;
        let observation_id = Self::observation_id(&handle);
        let target = key.clone();
        let decided = store::write(&self.daemon, move |tx| {
            if !proven
                || store::owner_request_pending(tx, &target)
                || store::settle_interrupted_effects(tx, &target, &observation_id)?.is_none()
            {
                return Ok(None);
            }
            match store::restart_still_current(tx, &target.agent_id, &intent_key)? {
                true => {
                    store::commit_retired_on_boot(tx, &target, fence, &intent_key)?;
                    Ok(Some(Reconciled::Retired))
                }
                false => {
                    store::abandon_retire(tx, &target, fence)?;
                    Ok(Some(Reconciled::RetireAbandoned))
                }
            }
        })
        .await?;
        match (decided, fence.state) {
            (Some(outcome), _) => Ok(outcome),
            (None, HandleState::RecoveryHold) => Ok(Reconciled::RecoveryHold),
            (None, _) => self.hold(key, fence).await,
        }
    }

    /// Boot reconciles every handle it can: an unreadable restart row holds only `key`, with the row as diagnostic.
    async fn isolate_unreadable(
        &self,
        key: &SessionKey,
        reconciled: Result<Reconciled, HibernationError>,
    ) -> Result<Reconciled, HibernationError> {
        let Err(HibernationError::Store(StoreError::UnreadableRestart(intent_key))) = reconciled
        else {
            return reconciled;
        };
        tracing::warn!(?key, %intent_key, "restart row unreadable; session held for the Owner");
        let target = key.clone();
        store::write(&self.daemon, move |tx| {
            store::hold_unreadable_restart(tx, &target, &intent_key)
        })
        .await?;
        Ok(Reconciled::RecoveryHold)
    }

    async fn hold(
        &self,
        key: SessionKey,
        fence: store::Fence,
    ) -> Result<Reconciled, HibernationError> {
        store::write(&self.daemon, move |tx| {
            store::hold_for_recovery(tx, &key, fence)
        })
        .await?;
        Ok(Reconciled::RecoveryHold)
    }
}

/// `claim` still holds: the row is at its fence and the request for its hold is claimed at its epoch, with no Stop or
/// Pause since (both drop the request).
fn owner_claim_current(
    tx: &crate::storage::Tx,
    key: &SessionKey,
    claim: OwnerClaim,
) -> Result<bool, StoreError> {
    if store::load(tx.sql, key)?.is_none_or(|row| row.fence() != claim.fence) {
        return Ok(false);
    }
    crate::mission::owner_recovery_claimed(tx, key, claim.hold_id, claim.epoch)
        .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))
}

fn provider_turn_id_of(attempt: &ActiveAttempt) -> Option<&str> {
    match &attempt.phase {
        AttemptPhase::Accepted { provider_turn_id } => provider_turn_id.as_deref(),
        AttemptPhase::Reserved => None,
    }
}

fn turn_of(attempt: &ActiveAttempt) -> TurnAttempt {
    TurnAttempt {
        intent_key: attempt.intent_key.clone(),
        turn_id: attempt.turn_id.clone(),
        turn_generation: attempt.turn_generation,
    }
}

/// A seed the provider accepted: the only open attempt boot may resume tracking for instead of holding.
fn is_acknowledged_seed(attempt: &ActiveAttempt) -> bool {
    attempt.kind == AttemptKind::Seed && matches!(attempt.phase, AttemptPhase::Accepted { .. })
}

/// `Done` first, then `Stopped`/`Failed`, then `Waiting`; every other state is never evicted.
fn eviction_rank(state: v1::AgentState) -> Option<u8> {
    match state {
        v1::AgentState::Done => Some(0),
        v1::AgentState::Stopped | v1::AgentState::Failed => Some(1),
        v1::AgentState::Waiting => Some(2),
        _ => None,
    }
}

fn agent_rank(tx: &crate::storage::Tx, agent_id: &str) -> Option<u8> {
    tx.get::<v1::Agent>(agent_id)
        .and_then(|agent| agent.state)
        .and_then(|raw| v1::AgentState::try_from(raw).ok())
        .and_then(eviction_rank)
}

#[cfg(test)]
mod tests {
    use akort_proto::v1::AgentState;

    use super::*;
    use crate::daemon::test_support::*;
    use crate::memory::FakeSampler;
    use crate::pool::{FakeAdapter, FakeCall, Reattached, SessionBinding};
    use crate::state::DaemonState;
    use crate::workspace::WorkspaceError;

    /// A fixed spec, standing in for akortd's workspace resolver.
    struct TestSpecs;

    impl LaunchSpecSource for TestSpecs {
        fn launch_spec(
            &self,
            _state: &DaemonState,
            _key: &SessionKey,
        ) -> Result<LaunchSpec, WorkspaceError> {
            Ok(LaunchSpec {
                cwd: std::env::temp_dir(),
                ..LaunchSpec::default()
            })
        }
    }

    fn test_specs() -> Arc<dyn LaunchSpecSource> {
        Arc::new(TestSpecs)
    }

    async fn spawn_fresh(adapter: &FakeAdapter, k: &SessionKey) -> SessionLaunch {
        let spec = LaunchSpec::default();
        let binding = SessionBinding::fresh(adapter.prepare(k, &spec).await.unwrap());
        adapter.spawn(k, &spec, &binding).await.unwrap()
    }

    /// Records a session process identity, so the host (not its absence) decides liveness.
    async fn record_process(daemon: &AkortDaemon, k: &SessionKey, pid: u32) {
        let (kk, launch) = (
            k.clone(),
            SessionLaunch {
                pid: Some(pid),
                start_identity: Some(format!("fake:{pid}")),
                external_session_id: format!("ext-{}", k.account_key),
                control_channel_uri: None,
                session_bind_token: "bind".into(),
                process_group_token: Some(crate::pool::process_group_token(u32::MAX)),
            },
        );
        store::write(daemon, move |tx| {
            store::put_session_process(tx, &kk, &launch, 1);
            Ok(())
        })
        .await
        .unwrap();
    }

    struct ExitedHost;
    impl ProcessHost for ExitedHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            Liveness::Exited
        }
    }

    struct Rig {
        _dir: TempDir,
        daemon: Arc<AkortDaemon>,
        clock: Arc<crate::clock::ManualClock>,
        sampler: Arc<FakeSampler>,
        claude: Arc<FakeAdapter>,
        codex: Arc<FakeAdapter>,
        hibernator: Hibernator,
    }

    fn rig(label: &str) -> Rig {
        rig_with_host(label, Arc::new(ExitedHost))
    }

    fn rig_with_host(label: &str, host: Arc<dyn ProcessHost>) -> Rig {
        let dir = TempDir::new(label);
        let clock = clock();
        let daemon = open(&dir, clock.clone());
        build(dir, daemon, clock, host)
    }

    fn build(
        dir: TempDir,
        daemon: Arc<AkortDaemon>,
        clock: Arc<crate::clock::ManualClock>,
        host: Arc<dyn ProcessHost>,
    ) -> Rig {
        let sampler = Arc::new(FakeSampler::new(10.0));
        let claude = Arc::new(FakeAdapter::new(
            "claude",
            RuntimeClass::PerSessionSubprocess,
        ));
        let codex = Arc::new(FakeAdapter::new("codex", RuntimeClass::Multiplexed));
        let hibernator = Hibernator::new(daemon.clone(), sampler.clone(), clock.clone(), host)
            .with_launch_specs(test_specs())
            .with_adapter("claude", claude.clone())
            .with_adapter("codex", codex.clone());
        Rig {
            _dir: dir,
            daemon,
            clock,
            sampler,
            claude,
            codex,
            hibernator,
        }
    }

    impl Rig {
        async fn warm(
            &self,
            k: &SessionKey,
            adapter: &FakeAdapter,
            last_activity_ms: i64,
        ) -> SessionLaunch {
            let launch = spawn_fresh(adapter, k).await;
            let (kk, l) = (k.clone(), launch.clone());
            store::write(&self.daemon, move |tx| {
                store::put_live_pin(tx, &kk);
                store::create_warm(tx, &kk, &l, last_activity_ms)
            })
            .await
            .unwrap();
            launch
        }

        fn now_ms(&self) -> i64 {
            self.clock.now().timestamp_millis()
        }

        async fn agent_state(&self, agent_id: &str) -> Option<i32> {
            let id = agent_id.to_owned();
            self.daemon
                .read(|state| state.get::<v1::Agent>(&id).and_then(|a| a.state))
        }
    }

    #[tokio::test]
    async fn pressure_hysteresis_enters_at_high_and_exits_at_low() {
        let rig = rig("hib-hysteresis");
        for (used, expected) in [
            (74.9, false),
            (75.0, true),
            (70.0, true),
            (65.1, true),
            (65.0, false),
            (70.0, false),
        ] {
            rig.sampler.set(used);
            let report = rig.hibernator.tick().await.unwrap();
            assert_eq!(report.pressure, expected, "at {used}%");
        }
    }

    #[tokio::test]
    async fn pressure_evicts_lru_by_priority_never_running_or_multiplexed() {
        let rig = rig("hib-priority");
        let now = rig.now_ms();
        let cases = [
            ("waiting-old", AgentState::Waiting, now - 50),
            ("waiting-new", AgentState::Waiting, now - 10),
            ("failed", AgentState::Failed, now - 5),
            ("done", AgentState::Done, now - 1),
            ("running", AgentState::Running, now - 100),
            ("needs-you", AgentState::NeedsYou, now - 100),
        ];
        for (agent, state, at) in cases {
            seed_agent(&rig.daemon, agent, state).await;
            rig.warm(&key(agent, "claude", "acct"), &rig.claude, at)
                .await;
        }
        seed_agent(&rig.daemon, "mux", AgentState::Done).await;
        rig.warm(&key("mux", "codex", "acct"), &rig.codex, now - 100)
            .await;

        rig.sampler.set(80.0);
        let report = rig.hibernator.tick().await.unwrap();
        let order: Vec<_> = report
            .hibernated
            .iter()
            .map(|(k, t)| (k.agent_id.as_str(), *t))
            .collect();
        assert_eq!(
            order,
            vec![
                ("done", Trigger::Pressure),
                ("failed", Trigger::Pressure),
                ("waiting-old", Trigger::Pressure),
                ("waiting-new", Trigger::Pressure)
            ]
        );
        for agent in ["running", "needs-you"] {
            assert_eq!(
                get(&rig.daemon, &key(agent, "claude", "acct")).await.state,
                HandleState::Warm
            );
        }
        assert_eq!(
            get(&rig.daemon, &key("mux", "codex", "acct")).await.state,
            HandleState::Warm
        );
        assert_eq!(rig.claude.total_live_sessions(), 2);
        assert_eq!(rig.agent_state("done").await, Some(AgentState::Done as i32));
        assert_eq!(
            rig.agent_state("waiting-old").await,
            Some(AgentState::Waiting as i32)
        );

        rig.sampler.set(60.0);
        let report = rig.hibernator.tick().await.unwrap();
        assert!(!report.pressure && report.hibernated.is_empty());
    }

    #[tokio::test]
    async fn idle_sessions_hibernate_without_pressure() {
        let rig = rig("hib-idle");
        let start = rig.now_ms();
        for agent in ["idle", "fresh"] {
            seed_agent(&rig.daemon, agent, AgentState::Waiting).await;
        }
        rig.warm(&key("idle", "claude", "acct"), &rig.claude, start)
            .await;
        rig.clock.advance(chrono::Duration::seconds(300));
        rig.warm(&key("fresh", "claude", "acct"), &rig.claude, rig.now_ms())
            .await;
        rig.clock.advance(chrono::Duration::seconds(299));
        assert!(rig.hibernator.tick().await.unwrap().hibernated.is_empty());
        rig.clock.advance(chrono::Duration::seconds(1));
        let report = rig.hibernator.tick().await.unwrap();
        assert_eq!(
            report.hibernated,
            vec![(key("idle", "claude", "acct"), Trigger::Idle)]
        );
        assert!(!report.pressure);
        assert_eq!(
            get(&rig.daemon, &key("fresh", "claude", "acct"))
                .await
                .state,
            HandleState::Warm
        );
    }

    #[tokio::test]
    async fn hibernate_commits_hash_verified_checkpoint_and_terminates() {
        let rig = rig("hib-checkpoint");
        let k = key("a1", "claude", "acct");
        seed_agent(&rig.daemon, "a1", AgentState::Done).await;
        rig.warm(&k, &rig.claude, 0).await;
        let handle = rig.hibernator.hibernate(&k).await.unwrap();
        assert_eq!(
            (handle.state, handle.process_gen),
            (HandleState::Hibernated, 2)
        );
        let checkpoint_ref = handle.checkpoint_ref.clone().unwrap();
        let manifest = read_checkpoint(rig.daemon.state_dir(), &checkpoint_ref).unwrap();
        assert!(manifest.matches(&handle));
        assert_eq!(rig.claude.live_sessions(&k), 0);
        let process_id = store::session_process_id(&k);
        assert!(
            rig.daemon
                .read(|s| s.get::<v1::OwnedProcess>(&process_id).is_none())
        );

        let (path, _) = checkpoint_ref.rsplit_once(CHECKPOINT_HASH_TAG).unwrap();
        std::fs::write(rig.daemon.state_dir().join(path), b"{}").unwrap();
        assert!(read_checkpoint(rig.daemon.state_dir(), &checkpoint_ref).is_err());
        assert!(read_checkpoint(rig.daemon.state_dir(), "../x#sha256:00").is_err());
    }

    #[tokio::test]
    async fn busy_or_running_agents_are_not_hibernated() {
        let rig = rig("hib-busy");
        let (busy, running) = (key("busy", "claude", "acct"), key("run", "claude", "acct"));
        seed_agent(&rig.daemon, "busy", AgentState::Waiting).await;
        seed_agent(&rig.daemon, "run", AgentState::Running).await;
        rig.warm(&busy, &rig.claude, 0).await;
        rig.warm(&running, &rig.claude, 0).await;
        store::write(&rig.daemon, |tx| {
            tx.sql.execute(
                "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor) VALUES ('mcp-ext:t:c', 'm', 'agents', 'busy', 1, 'claimed', 1)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(matches!(
            rig.hibernator.hibernate(&busy).await,
            Err(HibernationError::Store(StoreError::Busy(
                Busy::UnsettledEffects(1)
            )))
        ));
        assert!(matches!(
            rig.hibernator.hibernate(&running).await,
            Err(HibernationError::Store(StoreError::Busy(Busy::AgentActive)))
        ));
        assert_eq!(get(&rig.daemon, &busy).await.state, HandleState::Warm);
        assert_eq!(rig.claude.total_live_sessions(), 2);
    }

    #[tokio::test]
    async fn concurrent_wakes_launch_exactly_one_native_session() {
        let rig = rig("hib-wake");
        let k = key("a1", "claude", "acct");
        seed_agent(&rig.daemon, "a1", AgentState::Waiting).await;
        rig.warm(&k, &rig.claude, 0).await;
        rig.hibernator.hibernate(&k).await.unwrap();
        let (first, second) = tokio::join!(rig.hibernator.wake(&k), rig.hibernator.wake(&k));
        let resumed = [&first, &second]
            .iter()
            .filter(|r| matches!(r, Ok(WakeOutcome::Resumed { .. })))
            .count();
        assert_eq!(resumed, 1, "{first:?} {second:?}");
        assert_eq!(rig.claude.live_sessions(&k), 1);
        let handle = get(&rig.daemon, &k).await;
        assert_eq!(
            (handle.state, handle.launch_marker, handle.session_gen),
            (HandleState::Warm, LaunchMarker::Running, 2)
        );
        assert_eq!(rig.hibernator.wake(&k).await, Ok(WakeOutcome::AlreadyWarm));
        assert!(rig.claude.calls().iter().any(|c| matches!(c, FakeCall::Resume { external_session_id, .. } if external_session_id == "fake-session-1")));
    }

    #[tokio::test]
    async fn reconcile_hibernating_after_reopen_requires_verified_checkpoint() {
        let dir = TempDir::new("hib-reopen");
        let clock = clock();
        let daemon = open(&dir, clock.clone());
        let (valid, missing, corrupt) = (
            key("a1", "claude", "valid"),
            key("a1", "claude", "missing"),
            key("a1", "claude", "corrupt"),
        );
        let mut seeded = handle(&valid, HandleState::Hibernating);
        seeded.process_gen = 2;
        let good = write_checkpoint(
            daemon.state_dir(),
            &CheckpointManifest::of(&seeded, TurnFence::default(), 0),
        )
        .unwrap();
        seeded.checkpoint_ref = Some(good);
        seed(&daemon, seeded).await;
        seed(&daemon, handle(&missing, HandleState::Hibernating)).await;
        let mut bad = handle(&corrupt, HandleState::Hibernating);
        bad.checkpoint_ref = Some(format!("{CHECKPOINT_DIR}/nope.json{CHECKPOINT_HASH_TAG}00"));
        seed(&daemon, bad).await;
        for k in [&valid, &missing, &corrupt] {
            record_process(&daemon, k, 7).await;
        }
        daemon.shutdown();
        drop(daemon);

        let daemon = open(&dir, clock.clone());
        let rig = build(dir, daemon, clock, Arc::new(ExitedHost));
        let mut outcomes = rig.hibernator.reconcile_on_boot().await.unwrap();
        outcomes.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            outcomes,
            vec![
                (corrupt.clone(), Reconciled::RecoveryHold),
                (missing.clone(), Reconciled::RecoveryHold),
                (valid.clone(), Reconciled::Hibernated),
            ]
        );
        assert_eq!(
            get(&rig.daemon, &valid).await.state,
            HandleState::Hibernated
        );
    }

    /// Boot read-only rule: a turn that moved past the checkpoint commits `hibernated` and dispatch wakes it after boot.
    #[tokio::test]
    async fn boot_never_launches_a_hibernating_row_whose_turn_moved() {
        let dir = TempDir::new("hib-boot-turn-won");
        let clock = clock();
        let daemon = open(&dir, clock.clone());
        let k = key("a1", "claude", "acct");
        seed_agent(&daemon, "a1", AgentState::Waiting).await;
        seed_turn_meta(&daemon, "a1").await;
        pin(&daemon, &k).await;
        let mut seeded = handle(&k, HandleState::Hibernating);
        seeded.process_gen = 2;
        let manifest = CheckpointManifest::of(&seeded, TurnFence::default(), 0);
        seeded.checkpoint_ref = Some(write_checkpoint(daemon.state_dir(), &manifest).unwrap());
        seed(&daemon, seeded).await;
        record_process(&daemon, &k, 7).await;
        start_turn(&daemon, "a1").await;
        daemon.shutdown();
        drop(daemon);

        let daemon = open(&dir, clock.clone());
        let rig = build(dir, daemon, clock, Arc::new(ExitedHost));
        let outcomes = rig.hibernator.reconcile_on_boot().await.unwrap();
        assert_eq!(outcomes, vec![(k.clone(), Reconciled::Hibernated)]);
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Hibernated);
        assert_eq!(rig.claude.calls(), Vec::new(), "boot made a provider call");
        assert!(matches!(
            rig.hibernator.wake(&k).await,
            Ok(WakeOutcome::Resumed { .. })
        ));
    }

    fn resuming(k: &SessionKey, marker: LaunchMarker) -> SessionHandle {
        SessionHandle {
            session_gen: 3,
            resume_attempt_id: Some("attempt-1".into()),
            launch_marker: marker,
            ..handle(k, HandleState::Resuming)
        }
    }

    /// Boot is read-only for non-warm rows: a reconnectable Resuming row is held for the Owner, never reattached.
    #[tokio::test]
    async fn reconcile_resuming_holds_a_reconnectable_session_without_reattaching() {
        let rig = rig("hib-reattach");
        let k = key("a1", "codex", "acct");
        let launch = spawn_fresh(&rig.codex, &k).await;
        let mut row = resuming(&k, LaunchMarker::Spawning);
        row.control_channel_uri = launch.control_channel_uri.clone();
        row.session_bind_token = Some(launch.session_bind_token.clone());
        seed(&rig.daemon, row).await;
        rig.codex.script_reattach(Ok(Reattached {
            launch: launch.clone(),
            session_gen: 3,
        }));
        let outcomes = rig.hibernator.reconcile_on_boot().await.unwrap();
        assert_eq!(outcomes, vec![(k.clone(), Reconciled::RecoveryHold)]);
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::RecoveryHold);
        assert!(
            !rig.codex
                .calls()
                .iter()
                .any(|call| matches!(call, FakeCall::Reattach { .. })),
            "boot never reconnects a non-warm row: {:?}",
            rig.codex.calls()
        );
    }

    /// Boot reverts an unstarted reservation and launches nothing; the first dispatch after boot wakes it.
    #[tokio::test]
    async fn reconcile_resuming_pre_spawn_reverts_without_launching() {
        let rig = rig("hib-prespawn");
        let ok = key("a1", "claude", "ok");
        seed(&rig.daemon, resuming(&ok, LaunchMarker::PreSpawn)).await;
        pin(&rig.daemon, &ok).await;
        let outcomes = rig.hibernator.reconcile_on_boot().await.unwrap();
        assert_eq!(outcomes, vec![(ok.clone(), Reconciled::LaunchReverted)]);
        assert_eq!(get(&rig.daemon, &ok).await.state, HandleState::Hibernated);
        assert_eq!(rig.claude.live_sessions(&ok), 0, "boot launched nothing");
        assert!(
            matches!(
                rig.hibernator.wake(&ok).await,
                Ok(WakeOutcome::Resumed { session_gen: 4, .. })
            ),
            "the post-boot dispatch path relaunches it"
        );
        assert_eq!(rig.claude.live_sessions(&ok), 1);
    }

    #[tokio::test]
    async fn reconcile_resuming_spawning_holds_without_spawning() {
        let rig = rig("hib-spawning");
        let k = key("a1", "claude", "acct");
        seed(&rig.daemon, resuming(&k, LaunchMarker::Spawning)).await;
        assert_eq!(
            rig.hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::RecoveryHold)]
        );
        assert!(
            rig.claude
                .calls()
                .iter()
                .all(|c| !matches!(c, FakeCall::Spawn(_) | FakeCall::Resume { .. }))
        );
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::RecoveryHold);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn reconcile_resuming_live_orphan_is_held_never_signalled_never_warm() {
        use std::os::unix::process::CommandExt;

        use crate::pool::process_group_token;
        use crate::process::ProcfsHost;

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let rig = rig_with_host("hib-orphan", Arc::new(ProcfsHost));
        let k = key("a1", "claude", "acct");
        let mut row = resuming(&k, LaunchMarker::Spawning);
        row.process_group_token = Some(process_group_token(pid));
        row.control_channel_uri = Some("unix:///nowhere".into());
        row.session_bind_token = Some("bind".into());
        seed(&rig.daemon, row).await;
        let orphan = SessionLaunch {
            pid: Some(pid),
            start_identity: ProcfsHost::start_identity(pid),
            external_session_id: "ext".into(),
            control_channel_uri: None,
            session_bind_token: "bind".into(),
            process_group_token: Some(process_group_token(pid)),
        };
        let kk = k.clone();
        store::write(&rig.daemon, move |tx| {
            store::put_session_process(tx, &kk, &orphan, 3);
            Ok(())
        })
        .await
        .unwrap();

        assert_eq!(
            rig.hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::RecoveryHold)]
        );
        let survived = child.try_wait().unwrap().is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            survived,
            "boot is read-only: only the Owner's pass may signal"
        );
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::RecoveryHold);
        let process_id = store::session_process_id(&k);
        assert!(
            rig.daemon
                .read(|s| s.get::<v1::OwnedProcess>(&process_id).is_some()),
            "identity is kept until a later reconcile proves exit"
        );
        assert!(
            rig.claude
                .calls()
                .iter()
                .all(|c| !matches!(c, FakeCall::Spawn(_) | FakeCall::Resume { .. }))
        );
    }

    /// Not a valid pid (`> i32::MAX`): `terminate_verified` refuses it before any syscall, so no real process is signalled.
    const UNSIGNALLABLE_PID: u32 = u32::MAX;

    struct AliveHost;
    impl ProcessHost for AliveHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            Liveness::Alive
        }
    }

    /// A `recovery_hold` row with a verified checkpoint of its native session and a recorded process.
    async fn held_with_checkpoint(daemon: &AkortDaemon, k: &SessionKey) {
        let mut row = handle(k, HandleState::RecoveryHold);
        row.process_gen = 2;
        row.session_gen = 3;
        let mut manifest = CheckpointManifest::of(&row, TurnFence::default(), 0);
        manifest.session_gen = 2;
        row.checkpoint_ref = Some(write_checkpoint(daemon.state_dir(), &manifest).unwrap());
        seed(daemon, row).await;
        record_process(daemon, k, UNSIGNALLABLE_PID).await;
    }

    #[tokio::test]
    async fn recovery_hold_is_released_only_after_exit_claims_and_checkpoint_are_proven() {
        let alive = rig_with_host("hib-held-alive", Arc::new(AliveHost));
        let k = key("a1", "claude", "acct");
        held_with_checkpoint(&alive.daemon, &k).await;
        assert_eq!(
            alive.hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::RecoveryHold)],
            "unverified group: SIGTERM refused, process still alive"
        );
        let process_id = store::session_process_id(&k);
        assert!(
            alive
                .daemon
                .read(|s| s.get::<v1::OwnedProcess>(&process_id).is_some())
        );

        let exited = rig("hib-held-exited");
        held_with_checkpoint(&exited.daemon, &k).await;
        pin(&exited.daemon, &k).await;
        assert_eq!(
            exited.hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::Released)]
        );
        let released = get(&exited.daemon, &k).await;
        assert_eq!(
            (released.state, released.launch_marker),
            (HandleState::Hibernated, LaunchMarker::Idle)
        );
        assert!(
            exited
                .daemon
                .read(|s| s.get::<v1::OwnedProcess>(&process_id).is_none())
        );
        assert!(matches!(
            exited.hibernator.wake(&k).await,
            Ok(WakeOutcome::Resumed { .. })
        ));

        let unrecorded = rig("hib-held-unknown");
        let mut row = handle(&k, HandleState::RecoveryHold);
        row.process_gen = 2;
        row.checkpoint_ref = Some(
            write_checkpoint(
                unrecorded.daemon.state_dir(),
                &CheckpointManifest::of(&row, TurnFence::default(), 0),
            )
            .unwrap(),
        );
        seed(&unrecorded.daemon, row).await;
        assert_eq!(
            unrecorded.hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::RecoveryHold)],
            "no recorded identity is unknown, never exited"
        );
    }

    struct FixedHost(Liveness);
    impl ProcessHost for FixedHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            self.0
        }
    }

    #[tokio::test]
    async fn boot_releases_a_warm_subprocess_session_only_on_proven_exit() {
        for (liveness, expected) in [
            (Liveness::Exited, Reconciled::WarmReleased),
            (Liveness::Reused, Reconciled::WarmReleased),
            (Liveness::Unknown, Reconciled::RecoveryHold),
        ] {
            let rig = rig_with_host(
                &format!("hib-warm-{liveness:?}"),
                Arc::new(FixedHost(liveness)),
            );
            let k = key("a1", "claude", "acct");
            seed_agent(&rig.daemon, "a1", AgentState::Waiting).await;
            let launch = rig.warm(&k, &rig.claude, 0).await;
            assert_eq!(
                rig.hibernator.reconcile_on_boot().await.unwrap(),
                vec![(k.clone(), expected.clone())],
                "{liveness:?}"
            );
            let handle = get(&rig.daemon, &k).await;
            let process_id = store::session_process_id(&k);
            let recorded = rig
                .daemon
                .read(|s| s.get::<v1::OwnedProcess>(&process_id).is_some());
            if expected == Reconciled::RecoveryHold {
                assert_eq!(handle.state, HandleState::RecoveryHold);
                assert!(recorded, "identity kept until exit is proven");
                continue;
            }
            assert_eq!(handle.state, HandleState::Hibernated, "{liveness:?}");
            assert_eq!(
                handle.external_session_id,
                Some(launch.external_session_id.clone())
            );
            assert!(!recorded);
            assert!(matches!(
                rig.hibernator.wake(&k).await,
                Ok(WakeOutcome::Resumed { .. })
            ));
            assert!(
                rig.claude.calls().iter().any(|call| matches!(
                    call,
                    FakeCall::Resume { external_session_id, .. }
                        if *external_session_id == launch.external_session_id
                )),
                "native --resume of the surviving session id"
            );
        }
    }

    #[tokio::test]
    async fn boot_releases_a_warm_in_process_session_with_a_replay_for_the_next_turn() {
        let rig = rig("hib-warm-local");
        let local = Arc::new(FakeAdapter::new("local-v1", RuntimeClass::InProcess));
        let hibernator = Hibernator::new(
            rig.daemon.clone(),
            rig.sampler.clone(),
            rig.clock.clone(),
            Arc::new(ExitedHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter("local-v1", local.clone());
        let k = key("a1", "local-v1", "acct");
        let kk = k.clone();
        store::write(&rig.daemon, move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "thread-a1".into(),
                state: Some(AgentState::Waiting as i32),
                ..Default::default()
            });
            for ordinal in 1..=2u64 {
                let id = format!("item-{ordinal}");
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", &id, 1)),
                    thread_id: "thread-a1".into(),
                    ordinal,
                    body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                        text: format!("message {ordinal}"),
                        ..Default::default()
                    })),
                    ..Default::default()
                });
            }
            store::put_live_pin(tx, &kk);
            Ok(())
        })
        .await
        .unwrap();
        let launch = spawn_fresh(&local, &k).await;
        let (kk, l) = (k.clone(), launch);
        store::write(&rig.daemon, move |tx| {
            store::create_warm(tx, &kk, &l, 0)?;
            tx.sql.execute(
                "UPDATE session_handles SET last_delivered_ordinal = 2 WHERE agent_id = 'a1'",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        assert_eq!(
            hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::WarmReleasedViaHandoff)]
        );
        let released = get(&rig.daemon, &k).await;
        assert_eq!(
            (released.state, released.external_session_id.as_deref()),
            (HandleState::Hibernated, None)
        );
        assert!(matches!(
            hibernator.wake(&k).await,
            Ok(WakeOutcome::Resumed { .. })
        ));
        let attempt = crate::pool::TurnAttempt {
            intent_key: "i".into(),
            turn_id: "turn-next".into(),
            turn_generation: 1,
        };
        let kk = k.clone();
        let replay = store::write(&rig.daemon, move |tx| {
            store::pending_replay(tx, &kk, &attempt)
        })
        .await
        .unwrap()
        .expect("the lost in-process transcript is replayed");
        assert_eq!(
            (
                replay.covered_from,
                replay.covered_to,
                replay.messages.len()
            ),
            (1, 2, 2)
        );
    }

    #[tokio::test]
    async fn boot_reconcile_settles_only_claims_attributable_to_the_session() {
        let rig = rig("hib-claim-scope");
        let (held, sibling) = (key("a1", "claude", "acct-a"), key("a1", "claude", "acct-b"));
        // The sibling was already warm when the other account went into hold; no launch follows a hold.
        rig.warm(&sibling, &rig.claude, 0).await;
        held_with_checkpoint(&rig.daemon, &held).await;
        store::write(&rig.daemon, |tx| {
            tx.sql.execute(
                "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor) VALUES ('mcp-ext:t:c', 'm', 'agents', 'a1', 1, 'claimed', 1)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            rig.hibernator.reconcile_on_boot().await.unwrap(),
            vec![
                (sibling.clone(), Reconciled::RecoveryHold),
                (held.clone(), Reconciled::RecoveryHold)
            ],
            "neither session may settle a claim the other could own"
        );
        let state: String = rig
            .daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT state FROM effect_ledger WHERE effect_key = 'mcp-ext:t:c'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(state, "claimed", "the sibling account session may own it");
    }

    /// A shared host that never got ready and may still run is held by its pid: no second one starts until it is gone.
    #[tokio::test]
    async fn a_shared_host_that_may_still_run_is_held_with_its_process() {
        for (liveness, expected) in [
            (Liveness::Alive, Reconciled::RecoveryHold),
            (Liveness::Unknown, Reconciled::RecoveryHold),
            (Liveness::Exited, Reconciled::ReleasedViaHandoff),
        ] {
            let host = Arc::new(FixedHost(liveness));
            let rig = rig_with_host(&format!("hib-stray-{liveness:?}"), host);
            let k = key("a1", "codex", "acct");
            seed_agent(&rig.daemon, "a1", AgentState::Waiting).await;
            store::write(&rig.daemon, {
                let k = k.clone();
                move |tx| {
                    let mut agent = tx.get::<v1::Agent>("a1").cloned().expect("agent");
                    agent.thread_id = "thread-a1".into();
                    tx.put(agent);
                    store::put_live_pin(tx, &k);
                    store::put_handle(tx, &handle(&k, HandleState::Hibernated))
                }
            })
            .await
            .unwrap();
            let stray = PoolError::MayStillRun(Some(crate::pool::StrayProcess {
                pid: 4242,
                start_identity: "boot:1".into(),
            }));
            rig.codex.fail_next_prepare(stray.clone());
            assert_eq!(
                rig.hibernator.wake(&k).await,
                Err(HibernationError::Pool(stray))
            );
            assert_eq!(
                get(&rig.daemon, &k).await.state,
                HandleState::RecoveryHold,
                "{liveness:?}"
            );
            let process_id = store::session_process_id(&k);
            let process = rig
                .daemon
                .read(|s| s.get::<v1::OwnedProcess>(&process_id).cloned())
                .expect("the process stays known");
            assert_eq!(
                (process.pid, process.start_identity.as_str()),
                (4242, "boot:1")
            );
            assert_eq!(
                rig.hibernator.wake(&k).await,
                Ok(WakeOutcome::NotWakeable(HandleState::RecoveryHold))
            );
            assert_eq!(rig.codex.prepares(), 1, "no second host");
            assert_eq!(
                rig.hibernator.reconcile_on_boot().await.unwrap(),
                vec![(k.clone(), expected)],
                "{liveness:?}"
            );
        }
    }

    #[tokio::test]
    async fn ambiguous_launch_failure_holds_and_never_reopens_the_reservation() {
        let rig = rig("hib-ambiguous");
        let (ambiguous, unwired) = (key("a1", "claude", "x"), key("a2", "claude", "y"));
        for k in [&ambiguous, &unwired] {
            seed_agent(&rig.daemon, &k.agent_id, AgentState::Waiting).await;
            rig.warm(k, &rig.claude, 0).await;
            rig.hibernator.hibernate(k).await.unwrap();
        }
        rig.claude
            .fail_next_launch(PoolError::Launch("exit status unknown".into()));
        assert!(rig.hibernator.wake(&ambiguous).await.is_err());
        assert_eq!(
            get(&rig.daemon, &ambiguous).await.state,
            HandleState::RecoveryHold
        );
        assert_eq!(
            rig.hibernator.wake(&ambiguous).await,
            Ok(WakeOutcome::NotWakeable(HandleState::RecoveryHold))
        );

        rig.claude.fail_next_launch(PoolError::NotWired {
            adapter_key: "claude",
            operation: "resume",
        });
        assert!(rig.hibernator.wake(&unwired).await.is_err());
        assert_eq!(
            get(&rig.daemon, &unwired).await.state,
            HandleState::Hibernated,
            "typed non-execution reverts"
        );
        assert!(matches!(
            rig.hibernator.wake(&unwired).await,
            Ok(WakeOutcome::Resumed { .. })
        ));
        assert_eq!(rig.claude.live_sessions(&ambiguous), 0);
    }

    #[tokio::test]
    async fn write_checkpoint_creates_the_directory_chain_and_verify_rejects_other_bytes() {
        let dir = TempDir::new("hib-ckpt-chain");
        let state_dir = dir.0.join("fresh").join("state");
        let row = SessionHandle {
            process_gen: 2,
            ..handle(&key("a1", "claude", "acct"), HandleState::Hibernating)
        };
        let manifest = CheckpointManifest::of(&row, TurnFence::default(), 0);
        let checkpoint_ref = write_checkpoint(&state_dir, &manifest).unwrap();
        assert!(state_dir.join(CHECKPOINT_DIR).is_dir());
        verify_checkpoint(&state_dir, &checkpoint_ref, &manifest).unwrap();
        let other = CheckpointManifest {
            written_at_ms: 1,
            ..manifest.clone()
        };
        assert!(verify_checkpoint(&state_dir, &checkpoint_ref, &other).is_err());
        let (path, _) = checkpoint_ref.rsplit_once(CHECKPOINT_HASH_TAG).unwrap();
        std::fs::write(state_dir.join(path), b"{}").unwrap();
        assert!(verify_checkpoint(&state_dir, &checkpoint_ref, &manifest).is_err());
    }

    #[test]
    fn a_checkpoint_without_its_turn_fence_is_refused() {
        let dir = TempDir::new("hib-ckpt-no-turn");
        let row = handle(&key("a1", "claude", "acct"), HandleState::Hibernating);
        let manifest = CheckpointManifest::of(&row, TurnFence::default(), 0);
        let mut partial = serde_json::to_value(&manifest).unwrap();
        partial.as_object_mut().unwrap().remove("turn").unwrap();
        let body = partial.to_string();
        let relative = format!("{CHECKPOINT_DIR}/partial.json");
        std::fs::create_dir_all(dir.0.join(CHECKPOINT_DIR)).unwrap();
        std::fs::write(dir.0.join(&relative), &body).unwrap();
        let hash = hex::encode(sha2::Sha256::digest(&body));
        let refused = read_checkpoint(&dir.0, &format!("{relative}{CHECKPOINT_HASH_TAG}{hash}"));
        assert!(
            matches!(&refused, Err(HibernationError::Checkpoint(why)) if why.contains("missing field `turn`")),
            "{refused:?}"
        );
    }

    async fn seed_turn_meta(daemon: &AkortDaemon, agent_id: &str) {
        let id = agent_id.to_owned();
        store::write(daemon, move |tx| {
            tx.internal().agents.entry(id).or_default();
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn start_turn(daemon: &AkortDaemon, agent_id: &str) {
        let id = agent_id.to_owned();
        store::write(daemon, move |tx| {
            crate::scheduler::continue_turn(tx, &id);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn turn_or_pin_moving_between_pick_and_cas_keeps_session_warm() {
        let rig = rig("hib-turn-pick");
        let (turned, repinned) = (key("t1", "claude", "acct"), key("p1", "claude", "acct"));
        for agent in ["t1", "p1"] {
            seed_agent(&rig.daemon, agent, AgentState::Waiting).await;
            seed_turn_meta(&rig.daemon, agent).await;
        }
        rig.warm(&turned, &rig.claude, 0).await;
        rig.warm(&repinned, &rig.claude, 0).await;
        let picked = rig.hibernator.candidates().await.unwrap();
        assert_eq!(picked.len(), 2);
        start_turn(&rig.daemon, "t1").await;
        store::write(&rig.daemon, |tx| {
            let pin = v1::Pin {
                r#ref: Some(tx.make_ref("pins", "p1", 1)),
                agent_id: "p1".into(),
                generation: 7,
                ..Default::default()
            };
            tx.put(pin);
            Ok(())
        })
        .await
        .unwrap();
        for candidate in &picked {
            assert!(matches!(
                rig.hibernator.hibernate_candidate(candidate).await,
                Err(HibernationError::Store(StoreError::TurnMoved { .. }))
            ));
            let handle = get(&rig.daemon, &candidate.key).await;
            assert_eq!((handle.state, handle.process_gen), (HandleState::Warm, 1));
        }
        assert_eq!(rig.claude.total_live_sessions(), 2);
        assert!(
            rig.claude
                .calls()
                .iter()
                .all(|c| !matches!(c, FakeCall::Terminate(_)))
        );
    }

    /// Runs `then` right after the session process is terminated, before the hibernated commit.
    struct TurnOnTerminate {
        inner: Arc<FakeAdapter>,
        daemon: Arc<AkortDaemon>,
        agent_id: String,
        then: fn(&mut crate::storage::Tx, &str),
    }

    impl RuntimeAdapter for TurnOnTerminate {
        fn adapter_key(&self) -> &'static str {
            self.inner.adapter_key()
        }
        fn runtime_class(&self) -> RuntimeClass {
            self.inner.runtime_class()
        }
        fn spawn<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            binding: &'a SessionBinding,
        ) -> crate::Io<'a, Result<SessionLaunch, PoolError>> {
            self.inner.spawn(key, spec, binding)
        }
        fn resume<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            external_session_id: &'a str,
            binding: &'a SessionBinding,
        ) -> crate::Io<'a, Result<SessionLaunch, PoolError>> {
            self.inner.resume(key, spec, external_session_id, binding)
        }
        fn reattach<'a>(
            &'a self,
            key: &'a SessionKey,
            binding: &'a SessionBinding,
        ) -> crate::Io<
            'a,
            Result<super::super::pool::Reattached, super::super::pool::ReattachRefused>,
        > {
            self.inner.reattach(key, binding)
        }
        fn terminate<'a>(
            &'a self,
            launch: &'a SessionLaunch,
        ) -> crate::Io<'a, Result<super::super::pool::TerminateOutcome, PoolError>> {
            Box::pin(async move {
                let outcome = self.inner.terminate(launch).await;
                let (then, id) = (self.then, self.agent_id.clone());
                store::write(&self.daemon, move |tx| {
                    then(tx, &id);
                    Ok(())
                })
                .await
                .unwrap();
                outcome
            })
        }
    }

    #[tokio::test]
    async fn turn_started_before_hibernated_commit_resumes_the_session() {
        let rig = rig("hib-turn-commit");
        let k = key("a1", "claude", "acct");
        seed_agent(&rig.daemon, "a1", AgentState::Waiting).await;
        seed_turn_meta(&rig.daemon, "a1").await;
        rig.warm(&k, &rig.claude, 0).await;
        let hooked = Hibernator::new(
            rig.daemon.clone(),
            rig.sampler.clone(),
            rig.clock.clone(),
            Arc::new(ExitedHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter(
            "claude",
            Arc::new(TurnOnTerminate {
                inner: rig.claude.clone(),
                daemon: rig.daemon.clone(),
                agent_id: "a1".into(),
                then: |tx, id| crate::scheduler::continue_turn(tx, id),
            }),
        );
        assert!(matches!(
            hooked.hibernate(&k).await,
            Err(HibernationError::Store(StoreError::TurnMoved { .. }))
        ));
        let handle = get(&rig.daemon, &k).await;
        assert_eq!(
            (handle.state, handle.launch_marker, handle.session_gen),
            (HandleState::Warm, LaunchMarker::Running, 2)
        );
        assert_eq!(rig.claude.live_sessions(&k), 1);
        assert!(
            rig.claude
                .calls()
                .iter()
                .any(|c| matches!(c, FakeCall::Resume { .. }))
        );
    }

    fn stop(tx: &mut crate::storage::Tx, id: &str) {
        let request = v1::StopAgentRequest {
            meta: Some(v1::CommandMeta {
                target: Some(v1::Target {
                    environment_id: tx.env.to_owned(),
                    entity_id: Some(id.to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        crate::mission::stop_agent(tx, &request).expect("stop agent");
    }

    fn pause_and_turn(tx: &mut crate::storage::Tx, id: &str) {
        let mission = v1::Mission {
            r#ref: Some(tx.make_ref("missions", "m-paused", 1)),
            pause_phase: Some(v1::PausePhase::Paused as i32),
            ..Default::default()
        };
        tx.put(mission);
        if let Some(meta) = tx.internal().agents.get_mut(id) {
            meta.mission_id = "m-paused".into();
        }
        crate::scheduler::continue_turn(tx, id);
    }

    #[tokio::test]
    async fn stop_or_pause_moving_the_turn_never_relaunches_the_session() {
        for (label, then, fence) in [
            (
                "hib-stop-turn",
                stop as fn(&mut crate::storage::Tx, &str),
                ResumeFence::Stopped,
            ),
            ("hib-pause-turn", pause_and_turn, ResumeFence::Paused),
        ] {
            let rig = rig(label);
            let k = key("a1", "claude", "acct");
            seed_agent(&rig.daemon, "a1", AgentState::Waiting).await;
            seed_turn_meta(&rig.daemon, "a1").await;
            store::write(&rig.daemon, |tx| {
                let pin = v1::Pin {
                    r#ref: Some(tx.make_ref("pins", "a1", 1)),
                    agent_id: "a1".into(),
                    generation: 7,
                    ..Default::default()
                };
                tx.put(pin);
                Ok(())
            })
            .await
            .unwrap();
            rig.warm(&k, &rig.claude, 0).await;
            let before = store::write(&rig.daemon, |tx| Ok(store::turn_fence(tx, "a1")))
                .await
                .unwrap();
            let hooked = Hibernator::new(
                rig.daemon.clone(),
                rig.sampler.clone(),
                rig.clock.clone(),
                Arc::new(ExitedHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter(
                "claude",
                Arc::new(TurnOnTerminate {
                    inner: rig.claude.clone(),
                    daemon: rig.daemon.clone(),
                    agent_id: "a1".into(),
                    then,
                }),
            );
            let handle = hooked.hibernate(&k).await.unwrap();
            let after = store::write(&rig.daemon, |tx| Ok(store::turn_fence(tx, "a1")))
                .await
                .unwrap();
            assert_ne!(before, after, "{label}: the hook must move the turn fence");
            assert_eq!(handle.state, HandleState::Hibernated, "{label}");
            assert_eq!(rig.claude.live_sessions(&k), 0, "{label}");
            assert!(
                rig.claude
                    .calls()
                    .iter()
                    .all(|c| !matches!(c, FakeCall::Resume { .. })),
                "{label}"
            );
            assert_eq!(
                hooked.wake(&k).await,
                Ok(WakeOutcome::Fenced(fence)),
                "{label}"
            );
            assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Hibernated);
        }
    }

    #[tokio::test]
    async fn activity_after_the_pick_keeps_the_candidate_warm() {
        let rig = rig("hib-activity-moved");
        let k = key("a1", "claude", "acct");
        seed_agent(&rig.daemon, "a1", AgentState::Waiting).await;
        rig.warm(&k, &rig.claude, 0).await;
        let picked = rig.hibernator.candidates().await.unwrap();
        let (kk, now) = (k.clone(), rig.now_ms());
        store::write(&rig.daemon, move |tx| store::record_activity(tx, &kk, now))
            .await
            .unwrap();
        assert_eq!(
            rig.hibernator.hibernate_candidate(&picked[0]).await,
            Err(HibernationError::Store(StoreError::Busy(
                Busy::ActivityMoved
            )))
        );
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Warm);
        assert_eq!(rig.claude.live_sessions(&k), 1);
    }

    struct FailingSampler;
    impl MemorySampler for FailingSampler {
        fn used_pct(&self) -> Result<f64, MemoryError> {
            Err(MemoryError::Read("no sampler on this host".into()))
        }
    }

    #[tokio::test]
    async fn idle_eviction_keeps_working_when_the_sampler_fails() {
        let rig = rig("hib-sampler-fails");
        let hibernator = Hibernator::new(
            rig.daemon.clone(),
            Arc::new(FailingSampler),
            rig.clock.clone(),
            Arc::new(ExitedHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter("claude", rig.claude.clone());
        for agent in ["idle", "busy"] {
            seed_agent(&rig.daemon, agent, AgentState::Waiting).await;
        }
        rig.warm(&key("idle", "claude", "acct"), &rig.claude, 0)
            .await;
        rig.clock.advance(chrono::Duration::seconds(600));
        rig.warm(&key("busy", "claude", "acct"), &rig.claude, rig.now_ms())
            .await;
        let report = hibernator.tick().await.unwrap();
        assert_eq!(
            (report.used_pct, report.pressure),
            (None, false),
            "no pressure eviction on a failed sample"
        );
        assert_eq!(
            report.hibernated,
            vec![(key("idle", "claude", "acct"), Trigger::Idle)]
        );
    }

    /// Reports `high` until the first session is evicted, `low` afterwards.
    struct DropsAfterEviction {
        claude: Arc<FakeAdapter>,
        high: f64,
        low: f64,
    }
    impl MemorySampler for DropsAfterEviction {
        fn used_pct(&self) -> Result<f64, MemoryError> {
            let evicted = self
                .claude
                .calls()
                .iter()
                .any(|c| matches!(c, FakeCall::Terminate(_)));
            Ok(if evicted { self.low } else { self.high })
        }
    }

    #[tokio::test]
    async fn pressure_is_resampled_after_an_idle_eviction() {
        let rig = rig("hib-resample");
        let hibernator = Hibernator::new(
            rig.daemon.clone(),
            Arc::new(DropsAfterEviction {
                claude: rig.claude.clone(),
                high: 80.0,
                low: 60.0,
            }),
            rig.clock.clone(),
            Arc::new(ExitedHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter("claude", rig.claude.clone());
        seed_agent(&rig.daemon, "idle", AgentState::Done).await;
        seed_agent(&rig.daemon, "fresh", AgentState::Done).await;
        rig.warm(&key("idle", "claude", "acct"), &rig.claude, 0)
            .await;
        rig.clock.advance(chrono::Duration::seconds(600));
        rig.warm(&key("fresh", "claude", "acct"), &rig.claude, rig.now_ms())
            .await;
        let report = hibernator.tick().await.unwrap();
        assert_eq!(
            report.hibernated,
            vec![(key("idle", "claude", "acct"), Trigger::Idle)]
        );
        assert_eq!((report.used_pct, report.pressure), (Some(60.0), false));
        assert_eq!(
            get(&rig.daemon, &key("fresh", "claude", "acct"))
                .await
                .state,
            HandleState::Warm
        );
    }

    #[tokio::test]
    async fn boot_reconcile_settles_interrupted_effects_and_holds() {
        let rig = rig("hib-effects");
        let (clean, dirty) = (
            key("clean", "claude", "acct"),
            key("dirty", "claude", "acct"),
        );
        for k in [&clean, &dirty] {
            let mut row = handle(k, HandleState::Hibernating);
            row.process_gen = 2;
            let checkpoint = write_checkpoint(
                rig.daemon.state_dir(),
                &CheckpointManifest::of(&row, TurnFence::default(), 0),
            )
            .unwrap();
            row.checkpoint_ref = Some(checkpoint);
            seed(&rig.daemon, row).await;
            record_process(&rig.daemon, k, 7).await;
        }
        store::write(&rig.daemon, |tx| {
            tx.sql.execute(
                "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor) VALUES ('tool:t:c1', 'm', 'agents', 'dirty', 1, 'claimed', 1)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let mut outcomes = rig.hibernator.reconcile_on_boot().await.unwrap();
        outcomes.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            outcomes,
            vec![
                (clean.clone(), Reconciled::Hibernated),
                (dirty.clone(), Reconciled::RecoveryHold)
            ]
        );
        let (state, outcome, observations) = rig
            .daemon
            .query_ledger(|sql| {
                let row = sql.query_row(
                    "SELECT state, outcome FROM effect_ledger WHERE effect_key = 'tool:t:c1'",
                    [],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                )?;
                let observations: i64 = sql.query_row(
                    "SELECT COUNT(*) FROM effect_observations WHERE effect_key = 'tool:t:c1'",
                    [],
                    |row| row.get(0),
                )?;
                Ok((row.0, row.1, observations))
            })
            .await
            .unwrap();
        assert_eq!(
            (state.as_str(), outcome.as_deref(), observations),
            ("settled", Some(store::INTERRUPTED_EFFECT_OUTCOME), 1)
        );
    }

    #[tokio::test]
    async fn boot_reconcile_leaves_effects_claimed_while_process_is_unconfirmed() {
        let rig = rig_with_host("hib-effects-alive", Arc::new(AliveHost));
        let k = key("a1", "claude", "acct");
        seed(&rig.daemon, handle(&k, HandleState::Hibernating)).await;
        let orphan = SessionLaunch {
            pid: Some(UNSIGNALLABLE_PID),
            start_identity: Some("x".into()),
            external_session_id: "e".into(),
            control_channel_uri: None,
            session_bind_token: "b".into(),
            process_group_token: Some(crate::pool::process_group_token(u32::MAX)),
        };
        let kk = k.clone();
        store::write(&rig.daemon, move |tx| {
            store::put_session_process(tx, &kk, &orphan, 1);
            tx.sql.execute(
                "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor) VALUES ('tool:t:c1', 'm', 'agents', 'a1', 1, 'claimed', 1)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            rig.hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::RecoveryHold)]
        );
        let state: String = rig
            .daemon
            .query_ledger(|sql| {
                Ok(sql.query_row(
                    "SELECT state FROM effect_ledger WHERE effect_key = 'tool:t:c1'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(state, "claimed");
    }

    struct CountingSampler {
        samples: std::sync::atomic::AtomicUsize,
        sampled: Notify,
    }

    impl MemorySampler for CountingSampler {
        fn used_pct(&self) -> Result<f64, MemoryError> {
            self.samples.fetch_add(1, Ordering::SeqCst);
            self.sampled.notify_one();
            Ok(10.0)
        }
    }

    #[tokio::test]
    async fn run_loop_idles_without_candidates_ticks_with_them_and_stops_on_shutdown() {
        let rig = rig("hib-run");
        let sampler = Arc::new(CountingSampler {
            samples: Default::default(),
            sampled: Notify::new(),
        });
        let hibernator = Arc::new(
            Hibernator::new(
                rig.daemon.clone(),
                sampler.clone(),
                rig.clock.clone(),
                Arc::new(ExitedHost),
            )
            .with_launch_specs(test_specs())
            .with_adapter("claude", rig.claude.clone())
            .with_adapter("codex", rig.codex.clone()),
        );
        seed_agent(&rig.daemon, "mux", AgentState::Done).await;
        rig.warm(&key("mux", "codex", "acct"), &rig.codex, 0).await;

        let (stop, stopped) = watch::channel(false);
        let mut parks = hibernator.idle_parks();
        let looping = hibernator.clone();
        let idle =
            tokio::spawn(async move { looping.run(stopped, Duration::from_secs(3600)).await });
        parks.wait_for(|parked| *parked >= 1).await.unwrap();
        assert_eq!(sampler.samples.load(Ordering::SeqCst), 0);
        hibernator.notify_warm();
        parks.wait_for(|parked| *parked >= 2).await.unwrap();
        assert_eq!(
            sampler.samples.load(Ordering::SeqCst),
            0,
            "a wake without candidates re-parks without sampling"
        );
        stop.send(true).unwrap();
        idle.await.unwrap();

        let (stop, stopped) = watch::channel(false);
        let looping = hibernator.clone();
        let active =
            tokio::spawn(async move { looping.run(stopped, Duration::from_secs(3600)).await });
        seed_agent(&rig.daemon, "a1", AgentState::Waiting).await;
        rig.warm(&key("a1", "claude", "acct"), &rig.claude, rig.now_ms())
            .await;
        hibernator.notify_warm();
        sampler.sampled.notified().await;
        stop.send(true).unwrap();
        active.await.unwrap();
        assert!(sampler.samples.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            get(&rig.daemon, &key("a1", "claude", "acct")).await.state,
            HandleState::Warm
        );
    }

    /// Runs `then` inside the adapter's resume, after `spawning` committed and before `warm`.
    struct OnResume {
        inner: Arc<FakeAdapter>,
        daemon: Arc<AkortDaemon>,
        agent_id: String,
        then: fn(&mut crate::storage::Tx, &str),
    }

    impl RuntimeAdapter for OnResume {
        fn adapter_key(&self) -> &'static str {
            self.inner.adapter_key()
        }
        fn runtime_class(&self) -> RuntimeClass {
            self.inner.runtime_class()
        }
        fn spawn<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            binding: &'a SessionBinding,
        ) -> crate::Io<'a, Result<SessionLaunch, PoolError>> {
            self.inner.spawn(key, spec, binding)
        }
        fn resume<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            external_session_id: &'a str,
            binding: &'a SessionBinding,
        ) -> crate::Io<'a, Result<SessionLaunch, PoolError>> {
            Box::pin(async move {
                let (then, id) = (self.then, self.agent_id.clone());
                store::write(&self.daemon, move |tx| {
                    then(tx, &id);
                    Ok(())
                })
                .await
                .unwrap();
                self.inner
                    .resume(key, spec, external_session_id, binding)
                    .await
            })
        }
        fn reattach<'a>(
            &'a self,
            key: &'a SessionKey,
            binding: &'a SessionBinding,
        ) -> crate::Io<
            'a,
            Result<super::super::pool::Reattached, super::super::pool::ReattachRefused>,
        > {
            self.inner.reattach(key, binding)
        }
        fn terminate<'a>(
            &'a self,
            launch: &'a SessionLaunch,
        ) -> crate::Io<'a, Result<super::super::pool::TerminateOutcome, PoolError>> {
            self.inner.terminate(launch)
        }
    }

    fn pause(tx: &mut crate::storage::Tx, id: &str) {
        let mission = v1::Mission {
            r#ref: Some(tx.make_ref("missions", "m-paused", 1)),
            pause_phase: Some(v1::PausePhase::Paused as i32),
            ..Default::default()
        };
        tx.put(mission);
        if let Some(meta) = tx.internal().agents.get_mut(id) {
            meta.mission_id = "m-paused".into();
        }
    }

    async fn hibernated_agent(rig: &Rig, agent: &str) -> SessionKey {
        let k = key(agent, "claude", "acct");
        seed_agent(&rig.daemon, agent, AgentState::Waiting).await;
        seed_turn_meta(&rig.daemon, agent).await;
        rig.warm(&k, &rig.claude, 0).await;
        rig.hibernator.hibernate(&k).await.unwrap();
        k
    }

    fn resumes(adapter: &FakeAdapter) -> usize {
        adapter
            .calls()
            .iter()
            .filter(|c| matches!(c, FakeCall::Resume { .. } | FakeCall::Spawn(_)))
            .count()
    }

    #[tokio::test]
    async fn eight_concurrent_dispatches_resume_one_native_session() {
        let rig = rig("gate-concurrent");
        let k = hibernated_agent(&rig, "a1").await;
        let launched_before = resumes(&rig.claude);
        let gate: &dyn DispatchGate = &rig.hibernator;
        let decisions = tokio::join!(
            gate.await_dispatchable("a1"),
            gate.await_dispatchable("a1"),
            gate.await_dispatchable("a1"),
            gate.await_dispatchable("a1"),
            gate.await_dispatchable("a1"),
            gate.await_dispatchable("a1"),
            gate.await_dispatchable("a1"),
            gate.await_dispatchable("a1"),
        );
        let decisions = [
            decisions.0,
            decisions.1,
            decisions.2,
            decisions.3,
            decisions.4,
            decisions.5,
            decisions.6,
            decisions.7,
        ];
        assert!(
            decisions.iter().all(|d| *d == DispatchGateDecision::Ready),
            "{decisions:?}"
        );
        assert_eq!(resumes(&rig.claude) - launched_before, 1);
        assert_eq!(rig.claude.live_sessions(&k), 1);
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Warm);
    }

    #[tokio::test]
    async fn recovery_hold_blocks_dispatch_without_spawning() {
        let rig = rig("gate-held");
        let k = key("a1", "claude", "acct");
        seed_agent(&rig.daemon, "a1", AgentState::Waiting).await;
        seed(&rig.daemon, handle(&k, HandleState::RecoveryHold)).await;
        pin(&rig.daemon, &k).await;
        assert_eq!(
            rig.hibernator.await_dispatchable("a1").await,
            DispatchGateDecision::Blocked(DispatchBlock::RecoveryHold)
        );
        assert!(rig.claude.calls().is_empty());
    }

    #[tokio::test]
    async fn pause_blocks_dispatch_even_after_the_session_is_warm() {
        let rig = rig("gate-paused");
        let k = hibernated_agent(&rig, "a1").await;
        let hooked = Hibernator::new(
            rig.daemon.clone(),
            rig.sampler.clone(),
            rig.clock.clone(),
            Arc::new(ExitedHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter(
            "claude",
            Arc::new(OnResume {
                inner: rig.claude.clone(),
                daemon: rig.daemon.clone(),
                agent_id: "a1".into(),
                then: pause,
            }),
        );
        assert_eq!(
            hooked.await_dispatchable("a1").await,
            DispatchGateDecision::Blocked(DispatchBlock::Paused),
            "a Pause landing mid-resume wins at the warm re-check"
        );
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Warm);
        assert_eq!(
            hooked.await_dispatchable("a1").await,
            DispatchGateDecision::Blocked(DispatchBlock::Paused)
        );
    }

    #[tokio::test]
    async fn stopped_agent_is_never_relaunched_by_dispatch() {
        let rig = rig("gate-stopped");
        let k = hibernated_agent(&rig, "a1").await;
        let launched_before = resumes(&rig.claude);
        store::write(&rig.daemon, |tx| {
            stop(tx, "a1");
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            rig.hibernator.await_dispatchable("a1").await,
            DispatchGateDecision::Blocked(DispatchBlock::Stopped)
        );
        assert_eq!(resumes(&rig.claude), launched_before);
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Hibernated);
    }

    #[tokio::test]
    async fn agents_without_cold_sessions_are_ready_immediately() {
        let rig = rig("gate-ready");
        seed_agent(&rig.daemon, "none", AgentState::Waiting).await;
        assert_eq!(
            rig.hibernator.await_dispatchable("none").await,
            DispatchGateDecision::Ready
        );
        seed_agent(&rig.daemon, "mux", AgentState::Waiting).await;
        rig.warm(&key("mux", "codex", "acct"), &rig.codex, 0).await;
        assert_eq!(
            rig.hibernator.await_dispatchable("mux").await,
            DispatchGateDecision::Ready
        );
        assert_eq!(
            OpenGate.await_dispatchable("anything").await,
            DispatchGateDecision::Ready
        );
        assert!(rig.claude.calls().is_empty());
    }

    /// Records the env each launch carried; `seals` is what the adapter declares, `refuse_next` scripts one never-started refusal.
    struct EnvProbe {
        inner: Arc<FakeAdapter>,
        seals: bool,
        refuse_next: AtomicBool,
        /// Fails the next launch with this error after a shutdown-style fence moved its handle to `RecoveryHold`.
        late_error: parking_lot::Mutex<Option<(Arc<AkortDaemon>, PoolError)>>,
        /// Moves the agent's pin to a newer generation while the next launch is in flight, then lets it succeed.
        move_pin: parking_lot::Mutex<Option<Arc<AkortDaemon>>>,
        launched: parking_lot::Mutex<Vec<BTreeMap<String, String>>>,
    }

    impl EnvProbe {
        fn new(inner: Arc<FakeAdapter>, seals: bool) -> Arc<Self> {
            Arc::new(Self {
                inner,
                seals,
                refuse_next: AtomicBool::new(false),
                late_error: parking_lot::Mutex::new(None),
                move_pin: parking_lot::Mutex::new(None),
                launched: parking_lot::Mutex::new(Vec::new()),
            })
        }

        async fn admit(&self, key: &SessionKey, spec: &LaunchSpec) -> Result<(), PoolError> {
            self.launched.lock().push(spec.env.clone());
            let late = self.late_error.lock().take();
            if let Some((daemon, error)) = late {
                let target = key.clone();
                store::write(&daemon, move |tx| {
                    let handle = store::load(tx.sql, &target)?.expect("handle");
                    store::hold_for_recovery(tx, &target, handle.fence())
                })
                .await
                .expect("fence moves under the launch");
                return Err(error);
            }
            let moving = self.move_pin.lock().take();
            if let Some(daemon) = moving {
                let agent = key.agent_id.clone();
                store::write(&daemon, move |tx| {
                    let mut pin = tx.get::<v1::Pin>(&agent).cloned().expect("live pin");
                    pin.generation = crate::mcp::auth::next_pin_generation(tx, &agent, 1)
                        .map_err(|rejection| StoreError::Effect(format!("{rejection:?}")))?;
                    tx.put(pin);
                    Ok(())
                })
                .await
                .expect("the pin moves under the launch");
            }
            match self.refuse_next.swap(false, Ordering::SeqCst) {
                true => Err(PoolError::LaunchRefused("scripted refusal".into())),
                false => Ok(()),
            }
        }

        fn bearer(&self, launch: usize) -> Option<String> {
            self.launched.lock()[launch].get(ENV_AGENT_TOKEN).cloned()
        }
    }

    impl RuntimeAdapter for EnvProbe {
        fn adapter_key(&self) -> &'static str {
            self.inner.adapter_key()
        }
        fn runtime_class(&self) -> RuntimeClass {
            self.inner.runtime_class()
        }
        fn seals_agent_bearer(&self) -> bool {
            self.seals
        }
        fn spawn<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            binding: &'a SessionBinding,
        ) -> crate::Io<'a, Result<SessionLaunch, PoolError>> {
            Box::pin(async move {
                self.admit(key, spec).await?;
                self.inner.spawn(key, spec, binding).await
            })
        }
        fn resume<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            external_session_id: &'a str,
            binding: &'a SessionBinding,
        ) -> crate::Io<'a, Result<SessionLaunch, PoolError>> {
            Box::pin(async move {
                self.admit(key, spec).await?;
                self.inner
                    .resume(key, spec, external_session_id, binding)
                    .await
            })
        }
        fn reattach<'a>(
            &'a self,
            key: &'a SessionKey,
            binding: &'a SessionBinding,
        ) -> crate::Io<'a, Result<Reattached, super::super::pool::ReattachRefused>> {
            self.inner.reattach(key, binding)
        }
        fn terminate<'a>(
            &'a self,
            launch: &'a SessionLaunch,
        ) -> crate::Io<'a, Result<super::super::pool::TerminateOutcome, PoolError>> {
            self.inner.terminate(launch)
        }
    }

    /// Gives `agent` the role, mission and owner epoch a bearer is minted from; `with_mission` false leaves the mission unknown.
    async fn bearer_agent(daemon: &AkortDaemon, agent: &str, with_mission: bool) {
        let id = agent.to_owned();
        store::write(daemon, move |tx| {
            let mut record = tx.get::<v1::Agent>(&id).cloned().unwrap();
            record.role_key = "implementer".into();
            tx.put(record);
            tx.internal().agents.entry(id).or_default().mission_id = "m-bearer".into();
            if with_mission {
                tx.internal().missions.insert(
                    "m-bearer".into(),
                    crate::state::MissionMeta {
                        owner_epoch: 1,
                        ..Default::default()
                    },
                );
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    /// `(secret_digest, pin_generation, revoked)` of every bearer minted for `agent`, oldest first.
    async fn tokens(daemon: &AkortDaemon, agent: &str) -> Vec<(String, i64, bool)> {
        let agent = agent.to_owned();
        daemon
            .query_ledger(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT secret_digest, pin_generation, revoked FROM agent_tokens WHERE agent_id = ?1 ORDER BY rowid",
                )?;
                let rows = statement
                    .query_map([agent], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? != 0))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .unwrap()
    }

    fn bearer_hibernator(rig: &Rig, probe: &Arc<EnvProbe>) -> Hibernator {
        bearer_hibernator_on(rig, probe, Arc::new(ExitedHost))
    }

    fn bearer_hibernator_on(
        rig: &Rig,
        probe: &Arc<EnvProbe>,
        host: Arc<dyn ProcessHost>,
    ) -> Hibernator {
        Hibernator::new(
            rig.daemon.clone(),
            rig.sampler.clone(),
            rig.clock.clone(),
            host,
        )
        .with_launch_specs(test_specs())
        .with_adapter("claude", probe.clone())
        .with_token_authority(Arc::new(McpTokenAuthority::from_key([7; 32])))
    }

    #[tokio::test]
    async fn sealing_launch_mints_one_bearer_at_the_authorized_pin_and_a_respawn_supersedes_it() {
        let rig = rig("bearer-launch");
        let k = hibernated_agent(&rig, "a1").await;
        bearer_agent(&rig.daemon, "a1", true).await;
        let probe = EnvProbe::new(rig.claude.clone(), true);
        let hibernator = bearer_hibernator(&rig, &probe);
        let pin_gen = store::write(&rig.daemon, |tx| Ok(store::turn_fence(tx, "a1")))
            .await
            .unwrap()
            .pin_gen;

        assert!(matches!(
            hibernator.wake(&k).await.unwrap(),
            WakeOutcome::Resumed { .. }
        ));
        let first = probe.bearer(0).expect("the launch carried a bearer");
        let rows = tokens(&rig.daemon, "a1").await;
        assert_eq!(
            rows,
            vec![(
                crate::authz::token_digest_hex(&first),
                pin_gen as i64,
                false
            )]
        );

        hibernator.hibernate(&k).await.unwrap();
        assert!(matches!(
            hibernator.wake(&k).await.unwrap(),
            WakeOutcome::Resumed { .. }
        ));
        let second = probe.bearer(1).expect("the respawn carried a bearer");
        assert_ne!(first, second);
        let rows = tokens(&rig.daemon, "a1").await;
        assert_eq!(
            rows.iter().map(|row| row.2).collect::<Vec<_>>(),
            [true, false],
            "the respawn revoked the superseded bearer"
        );
        assert_eq!(rows[1].0, crate::authz::token_digest_hex(&second));
    }

    #[tokio::test]
    async fn cancelled_unstarted_launch_revokes_its_bearer_and_the_retry_mints_a_fresh_one() {
        let rig = rig("bearer-cancel");
        let k = hibernated_agent(&rig, "a1").await;
        bearer_agent(&rig.daemon, "a1", true).await;
        let probe = EnvProbe::new(rig.claude.clone(), true);
        let hibernator = bearer_hibernator(&rig, &probe);

        probe.refuse_next.store(true, Ordering::SeqCst);
        let refused = hibernator.wake(&k).await.unwrap_err();
        assert!(
            matches!(refused, HibernationError::Pool(PoolError::LaunchRefused(_))),
            "{refused:?}"
        );
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Hibernated);
        let cancelled = probe.bearer(0).expect("the refused launch was minted one");
        let rows = tokens(&rig.daemon, "a1").await;
        assert_eq!(
            rows,
            vec![(crate::authz::token_digest_hex(&cancelled), rows[0].1, true)],
            "the cancel revoked the bearer in its own tx"
        );

        assert!(matches!(
            hibernator.wake(&k).await.unwrap(),
            WakeOutcome::Resumed { .. }
        ));
        let retry = probe.bearer(1).expect("the retry minted a bearer");
        assert_ne!(cancelled, retry);
        let rows = tokens(&rig.daemon, "a1").await;
        assert_eq!(
            rows.iter().map(|row| row.2).collect::<Vec<_>>(),
            [true, false]
        );
        assert_eq!(rows[1].0, crate::authz::token_digest_hex(&retry));
    }

    #[tokio::test]
    async fn adapters_that_do_not_seal_never_get_a_bearer() {
        let rig = rig("bearer-unsealed");
        let k = hibernated_agent(&rig, "a1").await;
        bearer_agent(&rig.daemon, "a1", true).await;
        let probe = EnvProbe::new(rig.claude.clone(), false);
        let hibernator = bearer_hibernator(&rig, &probe);

        assert!(matches!(
            hibernator.wake(&k).await.unwrap(),
            WakeOutcome::Resumed { .. }
        ));
        assert_eq!(probe.bearer(0), None);
        assert!(tokens(&rig.daemon, "a1").await.is_empty());
    }

    #[tokio::test]
    async fn a_late_refusal_after_the_fence_moved_still_revokes_the_unstarted_bearer() {
        for error in [
            PoolError::LaunchRefused("late refusal".into()),
            PoolError::ResumeUnsupported("no native resume".into()),
        ] {
            let rig = rig("bearer-late-fence");
            let k = hibernated_agent(&rig, "a1").await;
            bearer_agent(&rig.daemon, "a1", true).await;
            let probe = EnvProbe::new(rig.claude.clone(), true);
            let hibernator = bearer_hibernator(&rig, &probe);
            *probe.late_error.lock() = Some((rig.daemon.clone(), error.clone()));

            assert!(hibernator.wake(&k).await.is_err(), "{error:?}");
            assert_eq!(get(&rig.daemon, &k).await.state, HandleState::RecoveryHold);
            let rows = tokens(&rig.daemon, "a1").await;
            assert_eq!(rows.len(), 1, "{error:?}: the launch minted its bearer");
            assert!(
                rows[0].2,
                "{error:?}: the bearer of a launch that never started stays live"
            );
        }
    }

    #[tokio::test]
    async fn a_launch_whose_pin_moved_never_publishes_warm_on_its_stale_bearer() {
        let rig = rig("bearer-pin-moved");
        let k = hibernated_agent(&rig, "a1").await;
        bearer_agent(&rig.daemon, "a1", true).await;
        let probe = EnvProbe::new(rig.claude.clone(), true);
        let hibernator = bearer_hibernator(&rig, &probe);
        let minted_at = store::write(&rig.daemon, |tx| Ok(store::turn_fence(tx, "a1")))
            .await
            .unwrap()
            .pin_gen;
        *probe.move_pin.lock() = Some(rig.daemon.clone());

        let moved = hibernator.wake(&k).await.unwrap();
        assert_eq!(moved, WakeOutcome::Superseded(DispatchBlock::FenceMoved));
        assert_eq!(
            get(&rig.daemon, &k).await.state,
            HandleState::Hibernated,
            "never warm on the stale bearer"
        );
        let rows = tokens(&rig.daemon, "a1").await;
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].1, rows[0].2), (minted_at as i64, true));

        let current = store::write(&rig.daemon, |tx| Ok(store::turn_fence(tx, "a1")))
            .await
            .unwrap()
            .pin_gen;
        assert!(current > minted_at);
        assert!(matches!(
            hibernator.wake(&k).await.unwrap(),
            WakeOutcome::Resumed { .. }
        ));
        let rows = tokens(&rig.daemon, "a1").await;
        assert_eq!(
            rows.iter().map(|row| (row.1, row.2)).collect::<Vec<_>>(),
            [(minted_at as i64, true), (current as i64, false)],
            "the relaunch holds a live bearer of the current pin"
        );
        assert_eq!(
            rows[1].0,
            crate::authz::token_digest_hex(&probe.bearer(1).expect("relaunch bearer"))
        );
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Warm);
    }

    #[tokio::test]
    async fn a_stale_launch_whose_exit_is_unconfirmed_is_held_with_its_identity() {
        for (liveness, label) in [(Liveness::Alive, "alive"), (Liveness::Unknown, "unknown")] {
            let rig = rig(&format!("bearer-stale-{label}"));
            let k = hibernated_agent(&rig, "a1").await;
            bearer_agent(&rig.daemon, "a1", true).await;
            let probe = EnvProbe::new(rig.claude.clone(), true);
            let hibernator = bearer_hibernator_on(&rig, &probe, Arc::new(FixedHost(liveness)));
            let hibernator = {
                let mut config = hibernator.config();
                config.exit_timeout = Duration::from_millis(60);
                hibernator.with_config(config)
            };
            *probe.move_pin.lock() = Some(rig.daemon.clone());

            let held = hibernator.wake(&k).await.unwrap_err();
            assert!(
                matches!(
                    held,
                    HibernationError::ExitTimeout | HibernationError::ExitUnconfirmed
                ),
                "{label}: {held:?}"
            );
            let handle = get(&rig.daemon, &k).await;
            assert_eq!(handle.state, HandleState::RecoveryHold, "{label}");
            let target = k.clone();
            let process = store::write(&rig.daemon, move |tx| {
                Ok(store::session_process(tx, &target))
            })
            .await
            .unwrap();
            assert!(
                process.is_some(),
                "{label}: the identity of a possibly live process must survive"
            );
            assert!(handle.external_session_id.is_some(), "{label}");
            assert!(
                tokens(&rig.daemon, "a1").await[0].2,
                "{label}: stale bearer revoked"
            );
        }
    }

    #[tokio::test]
    async fn a_mint_failure_refuses_the_launch_before_the_adapter_runs() {
        let rig = rig("bearer-mint-failure");
        let k = hibernated_agent(&rig, "a1").await;
        bearer_agent(&rig.daemon, "a1", false).await;
        let probe = EnvProbe::new(rig.claude.clone(), true);
        let hibernator = bearer_hibernator(&rig, &probe);

        let refused = hibernator.wake(&k).await.unwrap_err();
        assert!(
            matches!(&refused, HibernationError::Pool(PoolError::LaunchRefused(reason)) if reason.contains("agent bearer")),
            "{refused:?}"
        );
        assert!(probe.launched.lock().is_empty(), "no process was started");
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Hibernated);
        assert!(tokens(&rig.daemon, "a1").await.is_empty());
    }

    struct ReconnectableSubprocess {
        inner: Arc<FakeAdapter>,
        control_uri: String,
        reattach: parking_lot::Mutex<Option<Result<Reattached, ReattachRefused>>>,
        reattach_calls: parking_lot::Mutex<usize>,
    }

    impl ReconnectableSubprocess {
        fn new(uri: &str) -> Arc<Self> {
            Arc::new(Self {
                inner: Arc::new(FakeAdapter::new(
                    "claude",
                    RuntimeClass::PerSessionSubprocess,
                )),
                control_uri: uri.to_owned(),
                reattach: parking_lot::Mutex::new(None),
                reattach_calls: parking_lot::Mutex::new(0),
            })
        }

        fn script_reattach(&self, outcome: Result<Reattached, ReattachRefused>) {
            *self.reattach.lock() = Some(outcome);
        }

        fn reattach_calls(&self) -> usize {
            *self.reattach_calls.lock()
        }
    }

    impl RuntimeAdapter for ReconnectableSubprocess {
        fn adapter_key(&self) -> &'static str {
            self.inner.adapter_key()
        }

        fn runtime_class(&self) -> RuntimeClass {
            RuntimeClass::PerSessionSubprocess
        }

        fn reconnectable(&self) -> bool {
            true
        }

        fn prepare<'a>(
            &'a self,
            _key: &'a SessionKey,
            _spec: &'a LaunchSpec,
        ) -> crate::Io<'a, Result<crate::pool::Prepared, PoolError>> {
            let uri = self.control_uri.clone();
            Box::pin(async move {
                Ok(crate::pool::Prepared {
                    control_channel_uri: Some(uri),
                })
            })
        }

        fn spawn<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            binding: &'a SessionBinding,
        ) -> crate::Io<'a, Result<SessionLaunch, PoolError>> {
            self.inner.spawn(key, spec, binding)
        }

        fn resume<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            external_session_id: &'a str,
            binding: &'a SessionBinding,
        ) -> crate::Io<'a, Result<SessionLaunch, PoolError>> {
            self.inner.resume(key, spec, external_session_id, binding)
        }

        fn reattach<'a>(
            &'a self,
            _key: &'a SessionKey,
            _binding: &'a SessionBinding,
        ) -> crate::Io<'a, Result<Reattached, ReattachRefused>> {
            *self.reattach_calls.lock() += 1;
            let outcome = self
                .reattach
                .lock()
                .clone()
                .unwrap_or(Err(ReattachRefused::Mismatch));
            Box::pin(async move { outcome })
        }

        fn terminate<'a>(
            &'a self,
            launch: &'a SessionLaunch,
        ) -> crate::Io<'a, Result<TerminateOutcome, PoolError>> {
            self.inner.terminate(launch)
        }

        fn resume_tracking<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            attempt: &'a TurnAttempt,
            provider_turn_id: Option<&'a str>,
        ) -> crate::Io<'a, Result<(), PoolError>> {
            self.inner
                .resume_tracking(launch, attempt, provider_turn_id)
        }
    }

    async fn seed_warm_reconnectable(
        daemon: &Arc<AkortDaemon>,
        k: &SessionKey,
        control_uri: &str,
    ) -> SessionLaunch {
        let launch = SessionLaunch {
            pid: Some(4242),
            start_identity: Some("fake:4242".into()),
            external_session_id: "ext-claude-1".into(),
            control_channel_uri: Some(control_uri.to_owned()),
            session_bind_token: "bind-1".into(),
            process_group_token: Some(crate::pool::process_group_token(u32::MAX)),
        };
        let row = SessionHandle {
            key: k.clone(),
            state: HandleState::Warm,
            session_gen: 1,
            process_gen: 1,
            launch_marker: LaunchMarker::Idle,
            external_session_id: Some(launch.external_session_id.clone()),
            control_channel_uri: launch.control_channel_uri.clone(),
            resume_attempt_id: Some("fresh:1".into()),
            session_bind_token: Some(launch.session_bind_token.clone()),
            ..handle(k, HandleState::Warm)
        };
        seed(daemon, row).await;
        let kk = k.clone();
        let ll = launch.clone();
        store::write(daemon, move |tx| {
            store::put_session_process(tx, &kk, &ll, 1);
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &kk.agent_id, 1)),
                thread_id: format!("thread-{}", kk.agent_id),
                state: Some(AgentState::Running as i32),
                ..Default::default()
            });
            store::put_live_pin(tx, &kk);
            let meta = tx.internal().agents.entry(kk.agent_id.clone()).or_default();
            meta.turn_id = "turn-1".into();
            meta.turn_generation = 1;
            meta.turn_settled = false;
            Ok(())
        })
        .await
        .unwrap();
        launch
    }

    async fn seed_open_attempt(
        daemon: &Arc<AkortDaemon>,
        agent_id: &str,
        kind: AttemptKind,
        phase: AttemptPhase,
    ) -> ActiveAttempt {
        let attempt = ActiveAttempt {
            intent_key: format!("intent-{agent_id}"),
            turn_id: "turn-1".into(),
            turn_generation: 1,
            kind,
            key: crate::state::AttemptKey {
                harness_key: "claude".into(),
                provider_key: "anthropic".into(),
                account_key: "acct".into(),
            },
            session_gen: 1,
            session_bind_token: "bind-1".into(),
            pin_generation: 1,
            phase,
        };
        let agent = agent_id.to_owned();
        let a = attempt.clone();
        store::write(daemon, move |tx| {
            tx.internal()
                .agents
                .entry(agent)
                .or_default()
                .active_attempt = Some(a);
            Ok(())
        })
        .await
        .unwrap();
        attempt
    }

    #[tokio::test]
    async fn boot_reattaches_live_reconnectable_subprocess_session() {
        let rig = rig("hib-reattach-subproc");
        let k = key("a1", "claude", "acct");
        let adapter = ReconnectableSubprocess::new("unix:///tmp/shim-live.sock");
        let launch = seed_warm_reconnectable(&rig.daemon, &k, "unix:///tmp/shim-live.sock").await;
        adapter.script_reattach(Ok(Reattached {
            launch,
            session_gen: 1,
        }));
        let hibernator = Hibernator::new(
            rig.daemon.clone(),
            rig.sampler.clone(),
            rig.clock.clone(),
            Arc::new(FixedHost(Liveness::Alive)),
        )
        .with_launch_specs(test_specs())
        .with_adapter("claude", adapter);
        assert_eq!(
            hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::WarmReattached)]
        );
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Warm);
    }

    #[tokio::test]
    async fn boot_releases_reconnectable_subprocess_whose_shim_is_gone() {
        let rig = rig("hib-release-dead-shim");
        let k = key("a1", "claude", "acct");
        let adapter = ReconnectableSubprocess::new("unix:///tmp/shim-dead.sock");
        let _launch = seed_warm_reconnectable(&rig.daemon, &k, "unix:///tmp/shim-dead.sock").await;
        adapter.script_reattach(Err(ReattachRefused::Mismatch));
        let hibernator = Hibernator::new(
            rig.daemon.clone(),
            rig.sampler.clone(),
            rig.clock.clone(),
            Arc::new(FixedHost(Liveness::Exited)),
        )
        .with_launch_specs(test_specs())
        .with_adapter("claude", adapter);
        assert_eq!(
            hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::WarmReleased)]
        );
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Hibernated);
    }

    #[tokio::test]
    async fn boot_tracks_open_attempt_on_live_reattached_session() {
        let rig = rig("hib-track-open-attempt");
        let k = key("a1", "claude", "acct");
        let adapter = ReconnectableSubprocess::new("unix:///tmp/shim-track.sock");
        let launch = seed_warm_reconnectable(&rig.daemon, &k, "unix:///tmp/shim-track.sock").await;
        let attempt = seed_open_attempt(
            &rig.daemon,
            "a1",
            AttemptKind::Send,
            AttemptPhase::Accepted {
                provider_turn_id: Some("pt-send".into()),
            },
        )
        .await;
        let ledger = Arc::new(TurnLedger::manual(rig.daemon.clone()));
        adapter.script_reattach(Ok(Reattached {
            launch,
            session_gen: 1,
        }));
        adapter.inner.script_resume_tracking(Ok(()));
        let hibernator = Hibernator::new(
            rig.daemon.clone(),
            rig.sampler.clone(),
            rig.clock.clone(),
            Arc::new(FixedHost(Liveness::Alive)),
        )
        .with_launch_specs(test_specs())
        .with_ledger(ledger.clone())
        .with_adapter("claude", adapter.clone());
        assert_eq!(
            hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::AttemptTracked)]
        );
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::Warm);
        assert!(ledger.tracks(&attempt.intent_key));
        let turn = turn_of(&attempt);
        assert!(adapter.inner.calls().contains(&FakeCall::ResumeTracking {
            attempt: turn.clone(),
            provider_turn_id: Some("pt-send".into()),
        }));
        ledger.settled("a1", &turn, crate::pool::TurnOutcome::Completed);
        ledger.tick().await;
        assert_eq!(
            rig.daemon
                .read(|s| s.internal.agents["a1"].active_attempt.clone()),
            None
        );
        assert!(rig.daemon.read(|s| s.internal.agents["a1"].turn_settled));
    }

    #[tokio::test]
    async fn boot_holds_open_attempt_when_resume_tracking_fails() {
        let rig = rig("hib-hold-resume-fail");
        let k = key("a1", "claude", "acct");
        let adapter = ReconnectableSubprocess::new("unix:///tmp/shim-fail.sock");
        let launch = seed_warm_reconnectable(&rig.daemon, &k, "unix:///tmp/shim-fail.sock").await;
        let attempt = seed_open_attempt(
            &rig.daemon,
            "a1",
            AttemptKind::Send,
            AttemptPhase::Accepted {
                provider_turn_id: Some("pt-send".into()),
            },
        )
        .await;
        let ledger = Arc::new(TurnLedger::manual(rig.daemon.clone()));
        adapter.script_reattach(Ok(Reattached {
            launch,
            session_gen: 1,
        }));
        adapter
            .inner
            .script_resume_tracking(Err(PoolError::Launch("tracking failed".into())));
        let hibernator = Hibernator::new(
            rig.daemon.clone(),
            rig.sampler.clone(),
            rig.clock.clone(),
            Arc::new(FixedHost(Liveness::Alive)),
        )
        .with_launch_specs(test_specs())
        .with_ledger(ledger.clone())
        .with_adapter("claude", adapter);
        assert_eq!(
            hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::RecoveryHold)]
        );
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::RecoveryHold);
        assert!(
            !ledger.tracks(&attempt.intent_key),
            "failed resume_tracking must forget the attempt from the ledger"
        );
    }

    #[tokio::test]
    async fn boot_keeps_reserved_attempt_in_recovery_hold() {
        let rig = rig("hib-reserved-stays-held");
        let k = key("a1", "claude", "acct");
        let adapter = ReconnectableSubprocess::new("unix:///tmp/shim-reserved.sock");
        let launch =
            seed_warm_reconnectable(&rig.daemon, &k, "unix:///tmp/shim-reserved.sock").await;
        let attempt =
            seed_open_attempt(&rig.daemon, "a1", AttemptKind::Send, AttemptPhase::Reserved).await;
        let ledger = Arc::new(TurnLedger::manual(rig.daemon.clone()));
        adapter.script_reattach(Ok(Reattached {
            launch,
            session_gen: 1,
        }));
        adapter.inner.script_resume_tracking(Ok(()));
        let hibernator = Hibernator::new(
            rig.daemon.clone(),
            rig.sampler.clone(),
            rig.clock.clone(),
            Arc::new(FixedHost(Liveness::Alive)),
        )
        .with_launch_specs(test_specs())
        .with_ledger(ledger.clone())
        .with_adapter("claude", adapter.clone());
        assert_eq!(
            hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::RecoveryHold)]
        );
        assert_eq!(get(&rig.daemon, &k).await.state, HandleState::RecoveryHold);
        assert!(!ledger.tracks(&attempt.intent_key));
        assert!(
            adapter.reattach_calls() == 0 && adapter.inner.calls().is_empty(),
            "Reserved attempt must stay in RecoveryHold without reattaching"
        );
    }

    #[tokio::test]
    async fn seed_after_ack_reattaches_reconnectable_subprocess_and_returns_seed_tracked() {
        let rig1 = rig("hib-seed-reattach-subproc");
        let k = key("a1", "claude", "acct");
        let adapter = ReconnectableSubprocess::new("unix:///tmp/shim-seed.sock");
        let launch = seed_warm_reconnectable(&rig1.daemon, &k, "unix:///tmp/shim-seed.sock").await;
        let attempt = seed_open_attempt(
            &rig1.daemon,
            "a1",
            AttemptKind::Seed,
            AttemptPhase::Accepted {
                provider_turn_id: Some("pt-seed".into()),
            },
        )
        .await;
        let ledger = Arc::new(TurnLedger::manual(rig1.daemon.clone()));
        adapter.script_reattach(Ok(Reattached {
            launch,
            session_gen: 1,
        }));
        adapter.inner.script_resume_tracking(Ok(()));
        let hibernator = Hibernator::new(
            rig1.daemon.clone(),
            rig1.sampler.clone(),
            rig1.clock.clone(),
            Arc::new(FixedHost(Liveness::Alive)),
        )
        .with_launch_specs(test_specs())
        .with_ledger(ledger.clone())
        .with_adapter("claude", adapter);
        assert_eq!(
            hibernator.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::SeedTracked)]
        );
        assert_eq!(get(&rig1.daemon, &k).await.state, HandleState::Warm);
        assert!(ledger.tracks(&attempt.intent_key));

        // When the shim is gone and process exited, seed_after_ack falls through to runtime_liveness.
        let rig2 = rig("hib-seed-dead-subproc");
        let adapter2 = ReconnectableSubprocess::new("unix:///tmp/shim-seed-dead.sock");
        let _launch2 =
            seed_warm_reconnectable(&rig2.daemon, &k, "unix:///tmp/shim-seed-dead.sock").await;
        let _attempt2 = seed_open_attempt(
            &rig2.daemon,
            "a1",
            AttemptKind::Seed,
            AttemptPhase::Accepted {
                provider_turn_id: Some("pt-seed".into()),
            },
        )
        .await;
        adapter2.script_reattach(Err(ReattachRefused::Mismatch));
        let hibernator2 = Hibernator::new(
            rig2.daemon.clone(),
            rig2.sampler.clone(),
            rig2.clock.clone(),
            Arc::new(FixedHost(Liveness::Exited)),
        )
        .with_launch_specs(test_specs())
        .with_adapter("claude", adapter2);
        assert_eq!(
            hibernator2.reconcile_on_boot().await.unwrap(),
            vec![(k.clone(), Reconciled::SeedSettledInterrupted)]
        );
    }
}
