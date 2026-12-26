use std::path::PathBuf;

use rusqlite::types::Value;
use rusqlite::{Connection, params, params_from_iter};

use crate::error::DaemonError;
use crate::handoff;
use crate::storage::Tx;
use crate::usage::SampleSession;

/// `session_handles.checkpoint_ref` of a target that discarded its history through this ordinal.
pub const FRESH_CHECKPOINT_PREFIX: &str = "fresh:";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderSignal {
    pub http_status: Option<u16>,
    pub network_failure: bool,
    pub quota_window: Option<QuotaWindowKind>,
    /// `None` only when the provider gave no wait; [`UNUSABLE_RETRY_AFTER_MS`] when it gave one that cannot be used.
    pub retry_after_ms: Option<u64>,
    pub resets_at: Option<chrono::DateTime<chrono::Utc>>,
    pub session_missing: bool,
    pub credential_rejected: bool,
    pub unknown_model: bool,
    pub invalid_route: bool,
    pub reason_code: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaWindowKind {
    Burst,
    FiveHour,
    Weekly,
}

/// One real provider-reported quota window sample (e.g. `five_hour` or `seven_day`).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaWindowSample {
    pub window_key: String,
    pub used_fraction: f64,
    pub resets_at: Option<chrono::DateTime<chrono::Utc>>,
    pub measured_at: chrono::DateTime<chrono::Utc>,
}

/// Account-scoped `session_handles` primary key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionKey {
    pub agent_id: String,
    pub harness_key: String,
    pub provider_key: String,
    pub account_key: String,
}

impl SessionKey {
    /// The identity a usage sample from this key's session at `session_gen` carries; fixed at launch so a stale sample stays stale.
    pub fn sample_session(&self, session_gen: i64) -> SampleSession {
        SampleSession {
            harness_key: self.harness_key.clone(),
            provider_key: self.provider_key.clone(),
            account_key: self.account_key.clone(),
            session_gen: u64::try_from(session_gen).unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeClass {
    PerSessionSubprocess,
    Multiplexed,
    InProcess,
}

/// What [`RuntimeAdapter::prepare`] readied before any session RPC.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prepared {
    /// The reconnectable host the session will run on; `None` for adapters without one.
    pub control_channel_uri: Option<String>,
}

/// The daemon-owned identity a launch must carry, persisted before the spawn or session RPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionBinding {
    pub resume_attempt_id: String,
    pub session_gen: i64,
    pub session_bind_token: String,
    pub control_channel_uri: Option<String>,
}

impl SessionBinding {
    /// A first launch's binding (`session_gen` 1) on what `prepared` readied.
    pub fn fresh(prepared: Prepared) -> Self {
        Self {
            resume_attempt_id: format!("launch:{}", uuid::Uuid::now_v7()),
            session_gen: 1,
            session_bind_token: new_bind_token(),
            control_channel_uri: prepared.control_channel_uri,
        }
    }

    /// Rejects a launch that does not echo this binding, or that names a process for a session without one.
    pub fn check(&self, class: RuntimeClass, launch: &SessionLaunch) -> Result<(), PoolError> {
        let mismatch = |what: &str| Err(PoolError::BindingMismatch(what.to_owned()));
        if launch.external_session_id.is_empty() {
            return mismatch("empty external_session_id");
        }
        if launch.session_bind_token != self.session_bind_token {
            return mismatch("session_bind_token not echoed");
        }
        if launch.control_channel_uri != self.control_channel_uri {
            return mismatch("control_channel_uri differs from the prepared host");
        }
        let names_process = launch.pid.is_some()
            || launch.start_identity.is_some()
            || launch.process_group_token.is_some();
        if class != RuntimeClass::PerSessionSubprocess && names_process {
            return mismatch("a shared or in-process session must not claim a process");
        }
        Ok(())
    }
}

/// A fresh daemon-generated `session_bind_token`.
pub fn new_bind_token() -> String {
    format!("bind:{}", uuid::Uuid::now_v7())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLaunch {
    pub pid: Option<u32>,
    pub start_identity: Option<String>,
    pub external_session_id: String,
    pub control_channel_uri: Option<String>,
    pub session_bind_token: String,
    pub process_group_token: Option<String>,
}

/// Why a runtime never ran what it was given, in words fit for the thread: fixed text, labels, paths, exit codes and
/// containment's own errors, never what a provider or program wrote.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NotRun {
    #[error(
        "{adapter}: {error}. The sandbox did not start: check akort-mcp-bridge and bubblewrap, then send again."
    )]
    Sandbox {
        adapter: &'static str,
        error: String,
    },
    #[error("{adapter}: {error}")]
    Containment {
        adapter: &'static str,
        error: String,
    },
    #[error("{adapter} is installed at {}, which the sandbox cannot see (No such file or directory). Install it under /usr, then send again.", .program.display())]
    Hidden {
        adapter: &'static str,
        program: PathBuf,
    },
    #[error("{adapter} could not run: the sandbox could not start {} (exit code {exit_code})", .program.display())]
    Program {
        adapter: &'static str,
        program: PathBuf,
        exit_code: i32,
    },
    #[error("{adapter} exited before it was ready; see {}", .log.display())]
    ExitedUnready { adapter: &'static str, log: PathBuf },
    #[error("{0} was stopped before it got ready")]
    NotReady(&'static str),
    #[error("the {0} session ended before it took the message")]
    SessionOver(&'static str),
    #[error("{0} kept failing to start")]
    KeptFailing(String),
}

/// A process a failed launch may have left running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrayProcess {
    pub pid: u32,
    pub start_identity: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PoolError {
    #[error("{adapter_key}: {operation} is not wired yet")]
    NotWired {
        adapter_key: &'static str,
        operation: &'static str,
    },
    #[error("refusing to signal unverified process: {0}")]
    Unverified(String),
    #[error("unsupported on this platform: {0}")]
    Unsupported(&'static str),
    #[error("launch failed: {0}")]
    Launch(String),
    #[error("signal failed: {0}")]
    Signal(String),
    #[error("launch does not match its session binding: {0}")]
    BindingMismatch(String),
    #[error("launch refused: {0}")]
    LaunchRefused(String),
    /// The runtime is gone or shut to us and nothing it was given ever ran: a launch that died on its way, or a turn
    /// that found its session already over.
    #[error("{0}")]
    NeverRan(NotRun),
    /// A launch failed and its process, named when known, could not be proven gone: the session must be held.
    #[error("a runtime that never got ready may still run ({0:?})")]
    MayStillRun(Option<StrayProcess>),
    #[error("native resume unsupported: {0}")]
    ResumeUnsupported(String),
    /// The runtime permanently refused a delivered turn; retrying the same input cannot succeed.
    #[error("turn rejected: {0}")]
    TurnRejected(String),
    /// The provider answered the turn request with a refusal before accepting it, so it never ran; set only by an
    /// adapter that knows that, with the refusal's evidence. `error` is how the refusal maps otherwise.
    #[error("{error}")]
    Refused {
        error: Box<PoolError>,
        signal: Box<ProviderSignal>,
    },
}

impl PoolError {
    /// This error in words fit for the thread and the log: what a provider or program said is never quoted.
    pub fn shown(&self, who: &str) -> String {
        match self {
            Self::NotWired { .. }
            | Self::Unsupported(_)
            | Self::LaunchRefused(_)
            | Self::NeverRan(_) => self.to_string(),
            Self::Launch(_) | Self::ResumeUnsupported(_) => format!("{who} failed to launch"),
            Self::MayStillRun(_) => format!("{who} never got ready"),
            Self::Signal(_) | Self::Unverified(_) => {
                format!("the exit of {who} could not be proven")
            }
            Self::BindingMismatch(_) => format!("{who} answered for another session"),
            Self::TurnRejected(_) => format!("{who} refused the message"),
            Self::Refused { error, signal } => match signal.http_status {
                Some(status) => format!("{who} refused the message (HTTP {status})"),
                None => error.shown(who),
            },
        }
    }

    /// The error a refusal wraps, or this error itself.
    pub fn unrefused(&self) -> &PoolError {
        match self {
            Self::Refused { error, .. } => error.unrefused(),
            other => other,
        }
    }
}

pub fn process_group_token(pgid: u32) -> String {
    format!("pgid:{pgid}")
}

/// `OwnedProcess` ids for harness session processes; other agent processes are background commands.
pub const SESSION_PROCESS_PREFIX: &str = "harness-session:";
pub const MIGRATED_THREAD_META_PREFIX: &str = "migrated_thread:";
#[doc(hidden)]
pub const RETRY_ATTEMPT_PREFIX: &str = "retry:";
#[doc(hidden)]
pub const FRESH_ATTEMPT_PREFIX: &str = "launch:";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MigratedThreadMeta {
    pub source_flavor: String,
    pub source_thread_id: String,
    #[serde(default)]
    pub source_provider: Option<String>,
    #[serde(default)]
    pub source_model: Option<String>,
    #[serde(default)]
    pub native_session_id: Option<String>,
    pub imported_through_ordinal: u64,
}

pub fn migrated_thread_meta_key(agent_id: &str) -> String {
    format!("{MIGRATED_THREAD_META_PREFIX}{agent_id}")
}

pub fn read_migrated_thread_meta(
    sql: &rusqlite::Connection,
    agent_id: &str,
) -> Option<MigratedThreadMeta> {
    let key = migrated_thread_meta_key(agent_id);
    let raw = crate::storage::read_meta(sql, &key).ok()??;
    serde_json::from_str(&raw).ok()
}

pub fn write_migrated_thread_meta(
    sql: &rusqlite::Connection,
    agent_id: &str,
    meta: &MigratedThreadMeta,
) -> Result<(), rusqlite::Error> {
    let key = migrated_thread_meta_key(agent_id);
    let encoded = serde_json::to_string(meta)
        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
    sql.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, encoded],
    )?;
    Ok(())
}

pub fn delete_migrated_thread_meta(
    sql: &rusqlite::Connection,
    agent_id: &str,
) -> Result<(), rusqlite::Error> {
    let key = migrated_thread_meta_key(agent_id);
    sql.execute("DELETE FROM meta WHERE key = ?1", params![key])?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HandleState {
    Warm,
    Hibernating,
    Hibernated,
    Resuming,
    RecoveryHold,
    Closed,
}

impl HandleState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warm => "warm",
            Self::Hibernating => "hibernating",
            Self::Hibernated => "hibernated",
            Self::Resuming => "resuming",
            Self::RecoveryHold => "recovery_hold",
            Self::Closed => "closed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        [
            Self::Warm,
            Self::Hibernating,
            Self::Hibernated,
            Self::Resuming,
            Self::RecoveryHold,
            Self::Closed,
        ]
        .into_iter()
        .find(|state| state.as_str() == raw)
    }

    /// States in which the agent's work must not reach the session.
    pub fn holds_work(self) -> bool {
        matches!(
            self,
            Self::Hibernating | Self::Resuming | Self::RecoveryHold
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMarker {
    Idle,
    PreSpawn,
    Spawning,
    Running,
}

impl LaunchMarker {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::PreSpawn => "pre_spawn",
            Self::Spawning => "spawning",
            Self::Running => "running",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        [Self::Idle, Self::PreSpawn, Self::Spawning, Self::Running]
            .into_iter()
            .find(|marker| marker.as_str() == raw)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHandle {
    pub key: SessionKey,
    pub external_session_id: Option<String>,
    pub state: HandleState,
    pub process_gen: i64,
    pub session_gen: i64,
    pub resume_attempt_id: Option<String>,
    pub launch_marker: LaunchMarker,
    pub control_channel_uri: Option<String>,
    pub process_group_token: Option<String>,
    pub session_bind_token: Option<String>,
    pub last_delivered_ordinal: i64,
    pub last_activity_ms: i64,
    pub checkpoint_ref: Option<String>,
}

impl SessionHandle {
    pub fn fence(&self) -> Fence {
        Fence {
            state: self.state,
            process_gen: self.process_gen,
            session_gen: self.session_gen,
        }
    }

    /// The binding persisted by the resume reservation; `None` before one exists.
    pub fn binding(&self) -> Option<SessionBinding> {
        Some(SessionBinding {
            resume_attempt_id: self.resume_attempt_id.clone()?,
            session_gen: self.session_gen,
            session_bind_token: self.session_bind_token.clone()?,
            control_channel_uri: self.control_channel_uri.clone(),
        })
    }

    /// A first launch reserved by `reserve_fresh`: there was no session before it.
    pub fn is_fresh_attempt(&self) -> bool {
        self.resume_attempt_id
            .as_deref()
            .is_some_and(|id| id.starts_with(FRESH_ATTEMPT_PREFIX))
    }

    /// Where an attempt that provably launched nothing returns: `closed` for a first launch, else `hibernated`.
    #[doc(hidden)]
    pub fn unstarted_state(&self) -> HandleState {
        match self.is_fresh_attempt() {
            true => HandleState::Closed,
            false => HandleState::Hibernated,
        }
    }

    pub fn is_retry_attempt(&self) -> bool {
        self.resume_attempt_id
            .as_deref()
            .is_some_and(|id| id.starts_with(RETRY_ATTEMPT_PREFIX))
    }
}

/// The `(state, process_gen, session_gen)` a transition expects to find.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fence {
    pub state: HandleState,
    pub process_gen: i64,
    pub session_gen: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Busy {
    /// The agent is not in an evictable state (`Done`, `Stopped`, `Failed` or `Waiting`).
    AgentActive,
    /// The session saw activity after it was picked as an eviction candidate.
    ActivityMoved,
    UnsettledEffects(i64),
    Leases(usize),
    PendingApprovals(usize),
    BackgroundCommands(usize),
    /// A claimed outbox dispatch was authorized against this session (or no session); its delivery is in flight.
    DispatchClaimed(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    #[error("stale fence for {key:?}: expected {expected:?}")]
    StaleFence { key: SessionKey, expected: Fence },
    #[error("session handle {0:?} not found")]
    NotFound(SessionKey),
    #[error("session handle {0:?} already exists")]
    Exists(SessionKey),
    #[error("agent is not quiescent: {0:?}")]
    Busy(Busy),
    #[error("sqlite: {0}")]
    Sql(String),
    #[error("corrupt session handle: {0}")]
    Corrupt(String),
    #[error("writer unavailable: {0}")]
    Writer(String),
    #[error("agent turn moved from {expected:?} to {found:?}")]
    TurnMoved {
        expected: TurnFence,
        found: TurnFence,
    },
    #[error("effect reconciliation: {0}")]
    Effect(String),
    #[error("launch fenced: {0:?}")]
    Blocked(DispatchBlock),
    /// A restart row's payload no longer decodes; only its agent's sessions are held, every other one reconciles.
    #[error("restart row {0} is unreadable")]
    UnreadableRestart(String),
}

/// The agent's `(turn_generation, pin generation)` captured when an eviction candidate is picked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TurnFence {
    pub turn_gen: u64,
    pub pin_gen: u64,
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error.to_string())
    }
}

impl From<DaemonError> for StoreError {
    fn from(error: DaemonError) -> Self {
        match error {
            DaemonError::Sqlite(error) => error.into(),
            other => Self::Sql(other.to_string()),
        }
    }
}

#[doc(hidden)]
pub const COLUMNS: &str = "agent_id, harness_key, provider_key, account_key, external_session_id, state, process_gen, session_gen, resume_attempt_id, launch_marker_state, control_channel_uri, process_group_token, session_bind_token, last_delivered_ordinal, last_activity_ms, checkpoint_ref";

fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<SessionHandle, StoreError>> {
    let state: String = row.get(5)?;
    let marker: String = row.get(9)?;
    let (Some(state), Some(launch_marker)) =
        (HandleState::parse(&state), LaunchMarker::parse(&marker))
    else {
        return Ok(Err(StoreError::Corrupt(format!("{state}/{marker}"))));
    };
    Ok(Ok(SessionHandle {
        key: SessionKey {
            agent_id: row.get(0)?,
            harness_key: row.get(1)?,
            provider_key: row.get(2)?,
            account_key: row.get(3)?,
        },
        external_session_id: row.get(4)?,
        state,
        process_gen: row.get(6)?,
        session_gen: row.get(7)?,
        resume_attempt_id: row.get(8)?,
        launch_marker,
        control_channel_uri: row.get(10)?,
        process_group_token: row.get(11)?,
        session_bind_token: row.get(12)?,
        last_delivered_ordinal: row.get(13)?,
        last_activity_ms: row.get(14)?,
        checkpoint_ref: row.get(15)?,
    }))
}

#[doc(hidden)]
pub fn query(
    sql: &Connection,
    filter: &str,
    args: Vec<Value>,
) -> Result<Vec<SessionHandle>, StoreError> {
    let mut stmt = sql.prepare(&format!(
        "SELECT {COLUMNS} FROM session_handles {filter} ORDER BY agent_id, harness_key, provider_key, account_key"
    ))?;
    let rows = stmt
        .query_map(params_from_iter(args), decode)?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().collect()
}

#[doc(hidden)]
pub fn key_values(key: &SessionKey) -> Vec<Value> {
    vec![
        Value::Text(key.agent_id.clone()),
        Value::Text(key.harness_key.clone()),
        Value::Text(key.provider_key.clone()),
        Value::Text(key.account_key.clone()),
    ]
}

#[doc(hidden)]
pub const KEY_FILTER: &str =
    "WHERE agent_id = ?1 AND harness_key = ?2 AND provider_key = ?3 AND account_key = ?4";

pub fn load(sql: &Connection, key: &SessionKey) -> Result<Option<SessionHandle>, StoreError> {
    Ok(query(sql, KEY_FILTER, key_values(key))?.into_iter().next())
}

#[doc(hidden)]
pub fn require(sql: &Connection, key: &SessionKey) -> Result<SessionHandle, StoreError> {
    load(sql, key)?.ok_or_else(|| StoreError::NotFound(key.clone()))
}

pub fn list(
    sql: &Connection,
    state: Option<HandleState>,
) -> Result<Vec<SessionHandle>, StoreError> {
    match state {
        Some(state) => query(
            sql,
            "WHERE state = ?1",
            vec![Value::Text(state.as_str().to_owned())],
        ),
        None => query(sql, "", Vec::new()),
    }
}

pub fn list_for_agent(sql: &Connection, agent_id: &str) -> Result<Vec<SessionHandle>, StoreError> {
    query(
        sql,
        "WHERE agent_id = ?1",
        vec![Value::Text(agent_id.to_owned())],
    )
}

#[doc(hidden)]
pub fn text(value: Option<&str>) -> Value {
    value.map_or(Value::Null, |v| Value::Text(v.to_owned()))
}

#[doc(hidden)]
pub fn state(value: HandleState) -> Value {
    Value::Text(value.as_str().to_owned())
}

#[doc(hidden)]
pub fn marker(value: LaunchMarker) -> Value {
    Value::Text(value.as_str().to_owned())
}

/// Why the dispatcher must not start a turn now; the work stays queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchBlock {
    RecoveryHold,
    Paused,
    Stopped,
    /// The agent's turn, pin or live session moved since it was checked.
    FenceMoved,
    /// More than one provider's session matches the live pin's `(agent, harness, account)`.
    AmbiguousSession,
    /// Dispatch admission closed for graceful shutdown.
    ShuttingDown,
    /// The agent holds a REVOKING lease; its work waits until the lease settles.
    AdmissionFenced,
    ResumeFailed {
        reason: String,
    },
    /// The runtime permanently refused to resume this session at this turn; retrying cannot succeed until the turn or session moves.
    ResumeRefused {
        reason: String,
    },
}

/// What proves an earlier legacy UUID or procfs-less daemon instance has handed off and can no longer run in-process turns.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[doc(hidden)]
pub enum HandoffProof {
    /// Bound by the owning daemon itself to a verifiable native `DaemonInstance` (`pid@procfs:...` or `pid@flock:v1:...`);
    /// gone only once that process is verifiably gone.
    Process(String),
    /// Recorded by the owning daemon itself inside `Hibernator::drain` after terminating its own in-process sessions;
    /// valid only on a fresh boot of a different daemon instance.
    CleanDrain,
    /// Write-once OS boot id observed by a successor daemon when encountering a pre-upgrade legacy UUID stamp;
    /// gone only once the machine has rebooted into a different readable boot id.
    ObservedBoot(String),
}

/// Durable verified handoff attesting how an earlier daemon instance (such as a legacy UUID stamp) exited or drained.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[doc(hidden)]
pub struct VerifiedHandoff {
    pub from_instance: String,
    pub proof: HandoffProof,
}

impl VerifiedHandoff {
    #[doc(hidden)]
    pub fn verifiably_gone(
        &self,
        current_instance: &str,
        gone: &dyn Fn(&str) -> bool,
        current_boot_id: Option<&str>,
    ) -> bool {
        if self.from_instance.is_empty() || self.from_instance == current_instance {
            return false;
        }
        match &self.proof {
            HandoffProof::Process(bound) => bound != current_instance && gone(bound),
            // Self-attested strictly inside `Hibernator::drain` after closing admission and terminating all in-process sessions.
            HandoffProof::CleanDrain => true,
            HandoffProof::ObservedBoot(observed_boot) => {
                !observed_boot.is_empty()
                    && current_boot_id.is_some_and(|now| !now.is_empty() && now != observed_boot)
            }
        }
    }
}

/// The boot marker a retire leaves on the source row; `checkpoint_ref` = `retire:<intent_key>`.
pub const RETIRE_CHECKPOINT_PREFIX: &str = "retire:";

/// A retire marker that carries a `fresh:` watermark is `retire:fresh=<n>;<intent>`; no restart intent key starts with `fresh=`.
#[doc(hidden)]
pub const RETIRE_CARRIED_PREFIX: &str = "fresh=";

/// The one reading of `session_handles.checkpoint_ref`. Grammar, composed left to right:
/// `retire:[fresh=<n>;]<intent>` (a restart's boot marker), or `[fresh:<n>][|]<body>` where `<body>` is a native checkpoint
/// (`<path>#<hash>`) or `handoff:<packet_id>`. The `fresh` watermark is a floor on replay, kept until the launch commit consumes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckpointRef {
    pub fresh: Option<i64>,
    pub retire: Option<String>,
    pub native: Option<String>,
    pub handoff: Option<String>,
}

impl CheckpointRef {
    pub fn parse(raw: &str) -> Self {
        if let Some(body) = raw.strip_prefix(RETIRE_CHECKPOINT_PREFIX) {
            let carried = body
                .strip_prefix(RETIRE_CARRIED_PREFIX)
                .and_then(|carried| carried.split_once(';'))
                .and_then(|(watermark, intent)| Some((watermark.parse().ok()?, intent)));
            return match carried {
                Some((watermark, intent)) => Self {
                    fresh: Some(watermark),
                    retire: Some(intent.to_owned()),
                    ..Self::default()
                },
                None => Self {
                    retire: Some(body.to_owned()),
                    ..Self::default()
                },
            };
        }
        let (fresh, rest) = match raw.strip_prefix(handoff::FRESH_CHECKPOINT_PREFIX) {
            Some(body) => {
                let (watermark, rest) = match body.split_once('|') {
                    Some((watermark, rest)) => (watermark, Some(rest)),
                    None => (body, None),
                };
                match watermark.parse() {
                    Ok(watermark) => (Some(watermark), rest),
                    Err(_) => (None, Some(raw)),
                }
            }
            None => (None, Some(raw)),
        };
        let mut parsed = Self {
            fresh,
            ..Self::default()
        };
        if let Some(rest) = rest {
            match rest.strip_prefix(HANDOFF_CHECKPOINT_PREFIX) {
                Some(packet_id) => parsed.handoff = Some(packet_id.to_owned()),
                None => parsed.native = Some(rest.to_owned()),
            }
        }
        parsed
    }

    pub fn encode(&self) -> Option<String> {
        if let Some(intent) = &self.retire {
            let carried = self
                .fresh
                .map(|watermark| format!("{RETIRE_CARRIED_PREFIX}{watermark};"))
                .unwrap_or_default();
            return Some(format!("{RETIRE_CHECKPOINT_PREFIX}{carried}{intent}"));
        }
        let body = match (&self.native, &self.handoff) {
            (Some(native), _) => Some(native.clone()),
            (None, Some(packet_id)) => Some(format!("{HANDOFF_CHECKPOINT_PREFIX}{packet_id}")),
            (None, None) => None,
        };
        match (self.fresh, body) {
            (Some(watermark), Some(body)) => Some(format!(
                "{}{watermark}|{body}",
                handoff::FRESH_CHECKPOINT_PREFIX
            )),
            (Some(watermark), None) => {
                Some(format!("{}{watermark}", handoff::FRESH_CHECKPOINT_PREFIX))
            }
            (None, body) => body,
        }
    }

    /// Only the watermark, the part every transition other than the launch commit keeps.
    #[doc(hidden)]
    pub fn floor(&self) -> Self {
        Self {
            fresh: self.fresh,
            ..Self::default()
        }
    }

    #[doc(hidden)]
    pub fn with_native(&self, native: &str) -> Self {
        Self {
            native: Some(native.to_owned()),
            ..self.floor()
        }
    }

    #[doc(hidden)]
    pub fn with_handoff(&self, packet_id: &str) -> Self {
        Self {
            handoff: Some(packet_id.to_owned()),
            ..self.floor()
        }
    }

    #[doc(hidden)]
    pub fn value(&self) -> Value {
        text(self.encode().as_deref())
    }
}

impl SessionHandle {
    pub fn checkpoint(&self) -> CheckpointRef {
        self.checkpoint_ref
            .as_deref()
            .map(CheckpointRef::parse)
            .unwrap_or_default()
    }
}

pub const HANDOFF_CHECKPOINT_PREFIX: &str = "handoff:";

/// The row, if it is still at `expected`; checked before a multi-write transition so a stale fence writes nothing.
#[doc(hidden)]
pub fn require_fence(
    tx: &Tx,
    key: &SessionKey,
    expected: Fence,
) -> Result<SessionHandle, StoreError> {
    let current = require(tx.sql, key)?;
    match current.fence() == expected {
        true => Ok(current),
        false => Err(StoreError::StaleFence {
            key: key.clone(),
            expected,
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldReason {
    Hibernating,
    Resuming,
    RecoveryHold,
    /// The handle table could not be read; admission fails closed.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Admit,
    Hold { reason: HoldReason },
}

/// Whether new work for `agent_id` may enter its session; evaluate in the tx that admits the work.
pub fn admission(tx: &Tx, agent_id: &str) -> Admission {
    admission_for(tx.sql, agent_id)
}

/// The admission predicate over a connection; fails closed when the handle table cannot be read.
pub fn admission_for(sql: &Connection, agent_id: &str) -> Admission {
    let handles = match list_for_agent(sql, agent_id) {
        Ok(handles) => handles,
        Err(_) => {
            return Admission::Hold {
                reason: HoldReason::Unavailable,
            };
        }
    };
    let reason = handles.iter().find_map(|handle| match handle.state {
        HandleState::Hibernating => Some(HoldReason::Hibernating),
        HandleState::Resuming => Some(HoldReason::Resuming),
        HandleState::RecoveryHold => Some(HoldReason::RecoveryHold),
        _ => None,
    });
    match reason {
        Some(reason) => Admission::Hold { reason },
        None => Admission::Admit,
    }
}
