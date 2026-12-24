//! Durable `session_handles` rows: fenced CAS state transitions and the admission gate.

use std::sync::Arc;

use akort_proto::v1;
use parking_lot::Mutex;
use rusqlite::types::Value;
use rusqlite::{Connection, params, params_from_iter};

use super::pool::{
    HandoffReplay, ReplayMessage, ReplayRole, SessionBinding, SessionKey, SessionLaunch,
    TurnAttempt, new_bind_token,
};
use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::handoff::{self, TRANSCRIPT_ARTIFACT_PREFIX};
use crate::mission::{RestartEnvelopes, RestartPhase, RestartProgress};
use crate::state::{ActiveAttempt, AttemptPhase, ref_id};
use crate::storage::Tx;
use crate::transcript::saturated_range;

/// `OwnedProcess` ids for harness session processes; other agent processes are background commands.
pub const SESSION_PROCESS_PREFIX: &str = "harness-session:";
pub const MIGRATED_THREAD_META_PREFIX: &str = "migrated_thread:";
const RETRY_ATTEMPT_PREFIX: &str = "retry:";
const FRESH_ATTEMPT_PREFIX: &str = "launch:";
const MIGRATION_REPLAY_MAX_TOKENS: usize = 2_000;
const MIGRATION_REPLAY_MAX_BYTES: usize = 8_000;
const MIGRATION_TAIL_MSG_MAX_BYTES: usize = 1_200;
const MIGRATION_SUMMARY_EXCERPT_BYTES: usize = 200;
const MIGRATION_MIN_MSG_BYTES: usize = 64;
const MIGRATION_MIN_MSG_TOKENS: usize = 20;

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
    fn unstarted_state(&self) -> HandleState {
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

pub fn turn_fence(tx: &Tx, agent_id: &str) -> TurnFence {
    TurnFence {
        turn_gen: tx
            .internal_ref()
            .agents
            .get(agent_id)
            .map(|meta| meta.turn_generation)
            .unwrap_or_default(),
        pin_gen: tx
            .get::<v1::Pin>(agent_id)
            .map(|pin| pin.generation)
            .unwrap_or_default(),
    }
}

fn check_turn_fence(tx: &Tx, agent_id: &str, expected: TurnFence) -> Result<(), StoreError> {
    let found = turn_fence(tx, agent_id);
    if found == expected {
        Ok(())
    } else {
        Err(StoreError::TurnMoved { expected, found })
    }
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

/// Runs `decide` under the daemon's SQLite writer; any `Err` rolls the whole transaction back.
pub async fn write<R: Send + 'static>(
    daemon: &AkortDaemon,
    decide: impl FnOnce(&mut Tx) -> Result<R, StoreError> + Send + 'static,
) -> Result<R, StoreError> {
    let failure = Arc::new(Mutex::new(None));
    let slot = failure.clone();
    let outcome = daemon
        .host(move |tx| {
            decide(tx).map_err(|error| {
                *slot.lock() = Some(error);
                crate::error::issue(v1::IssueCode::RevisionConflict)
            })
        })
        .await
        .map_err(|status| StoreError::Writer(status.to_string()))?;
    match outcome {
        Ok(value) => Ok(value),
        Err(rejection) => Err(failure
            .lock()
            .take()
            .unwrap_or_else(|| StoreError::Writer(format!("{rejection:?}")))),
    }
}

const COLUMNS: &str = "agent_id, harness_key, provider_key, account_key, external_session_id, state, process_gen, session_gen, resume_attempt_id, launch_marker_state, control_channel_uri, process_group_token, session_bind_token, last_delivered_ordinal, last_activity_ms, checkpoint_ref";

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

fn query(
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

fn key_values(key: &SessionKey) -> Vec<Value> {
    vec![
        Value::Text(key.agent_id.clone()),
        Value::Text(key.harness_key.clone()),
        Value::Text(key.provider_key.clone()),
        Value::Text(key.account_key.clone()),
    ]
}

const KEY_FILTER: &str =
    "WHERE agent_id = ?1 AND harness_key = ?2 AND provider_key = ?3 AND account_key = ?4";

pub fn load(sql: &Connection, key: &SessionKey) -> Result<Option<SessionHandle>, StoreError> {
    Ok(query(sql, KEY_FILTER, key_values(key))?.into_iter().next())
}

fn require(sql: &Connection, key: &SessionKey) -> Result<SessionHandle, StoreError> {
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

pub fn session_process_id(key: &SessionKey) -> String {
    format!(
        "{SESSION_PROCESS_PREFIX}{}:{}:{}:{}",
        key.agent_id, key.harness_key, key.provider_key, key.account_key
    )
}

/// The verified process identity recorded for the session, if it has a child process.
pub fn session_process(tx: &Tx, key: &SessionKey) -> Option<v1::OwnedProcess> {
    tx.get::<v1::OwnedProcess>(&session_process_id(key))
        .cloned()
}

/// Rebuilds the adapter launch for a handle from its row and recorded process identity.
pub fn launch_of(handle: &SessionHandle, process: Option<&v1::OwnedProcess>) -> SessionLaunch {
    SessionLaunch {
        pid: process.map(|p| p.pid),
        start_identity: process.map(|p| p.start_identity.clone()),
        external_session_id: handle.external_session_id.clone().unwrap_or_default(),
        control_channel_uri: handle.control_channel_uri.clone(),
        session_bind_token: handle.session_bind_token.clone().unwrap_or_default(),
        process_group_token: handle.process_group_token.clone(),
    }
}

fn record_process(tx: &mut Tx, key: &SessionKey, launch: &SessionLaunch, session_gen: i64) {
    let id = session_process_id(key);
    match (launch.pid, launch.start_identity.as_deref()) {
        (Some(pid), Some(start_identity)) => {
            let process = v1::OwnedProcess {
                r#ref: Some(tx.make_ref("processes", &id, session_gen.max(0) as u64)),
                environment_id: tx.env.to_owned(),
                agent_id: key.agent_id.clone(),
                pid,
                start_identity: start_identity.to_owned(),
                command_label: key.harness_key.clone(),
                started_at: Some(crate::clock::ts(tx.now)),
            };
            tx.put(process);
        }
        _ => forget_process(tx, key),
    }
}

fn forget_process(tx: &mut Tx, key: &SessionKey) {
    let id = session_process_id(key);
    if tx.get::<v1::OwnedProcess>(&id).is_some() {
        tx.remove::<v1::OwnedProcess>(&id);
    }
}

/// Compare-and-set on `(key, state, process_gen, session_gen[, marker])`; 0 rows changed is a stale fence.
fn cas(
    tx: &Tx,
    key: &SessionKey,
    expected: Fence,
    marker: Option<LaunchMarker>,
    set: &[(&str, Value)],
) -> Result<SessionHandle, StoreError> {
    let mut args = key_values(key);
    let assignments: Vec<String> = set
        .iter()
        .enumerate()
        .map(|(i, (column, value))| {
            args.push(value.clone());
            format!("{column} = ?{}", i + 5)
        })
        .collect();
    let base = args.len();
    args.push(Value::Text(expected.state.as_str().to_owned()));
    args.push(Value::Integer(expected.process_gen));
    args.push(Value::Integer(expected.session_gen));
    let mut filter = format!(
        "{KEY_FILTER} AND state = ?{} AND process_gen = ?{} AND session_gen = ?{}",
        base + 1,
        base + 2,
        base + 3
    );
    if let Some(marker) = marker {
        args.push(Value::Text(marker.as_str().to_owned()));
        filter.push_str(&format!(" AND launch_marker_state = ?{}", base + 4));
    }
    let changed = tx.sql.execute(
        &format!(
            "UPDATE session_handles SET {} {filter}",
            assignments.join(", ")
        ),
        params_from_iter(args),
    )?;
    if changed == 0 {
        return Err(StoreError::StaleFence {
            key: key.clone(),
            expected,
        });
    }
    require(tx.sql, key)
}

fn text(value: Option<&str>) -> Value {
    value.map_or(Value::Null, |v| Value::Text(v.to_owned()))
}

fn state(value: HandleState) -> Value {
    Value::Text(value.as_str().to_owned())
}

fn marker(value: LaunchMarker) -> Value {
    Value::Text(value.as_str().to_owned())
}

/// Inserts a fresh `warm`/`running` handle for a newly launched session.
pub fn create_warm(
    tx: &mut Tx,
    key: &SessionKey,
    launch: &SessionLaunch,
    now_ms: i64,
) -> Result<SessionHandle, StoreError> {
    if load(tx.sql, key)?.is_some() {
        return Err(StoreError::Exists(key.clone()));
    }
    if agent_has_recovery_hold(tx, &key.agent_id)? {
        return Err(StoreError::Blocked(DispatchBlock::RecoveryHold));
    }
    tx.sql.execute(
        "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, external_session_id, state, process_gen, session_gen, launch_marker_state, control_channel_uri, process_group_token, session_bind_token, last_activity_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, 'warm', 1, 1, 'running', ?6, ?7, ?8, ?9)",
        params![
            key.agent_id,
            key.harness_key,
            key.provider_key,
            key.account_key,
            launch.external_session_id,
            launch.control_channel_uri,
            launch.process_group_token,
            launch.session_bind_token,
            now_ms
        ],
    )?;
    record_process(tx, key, launch, 1);
    require(tx.sql, key)
}

/// Records session activity; only a `warm` handle is touched.
pub fn record_activity(tx: &Tx, key: &SessionKey, now_ms: i64) -> Result<bool, StoreError> {
    let mut args = key_values(key);
    args.push(Value::Integer(now_ms));
    let changed = tx.sql.execute(
        &format!(
            "UPDATE session_handles SET last_activity_ms = ?5 {KEY_FILTER} AND state = 'warm'"
        ),
        params_from_iter(args),
    )?;
    Ok(changed == 1)
}

/// Zero unsettled agent effects (incl. MCP claims), leases, pending approvals and background commands.
pub fn quiescence(tx: &Tx, agent_id: &str) -> Result<(), Busy> {
    let unsettled: i64 = tx
        .sql
        .query_row(
            "SELECT COUNT(*) FROM effect_ledger WHERE target_kind = 'agents' AND target_id = ?1 AND state = 'claimed'",
            params![agent_id],
            |row| row.get(0),
        )
        .unwrap_or(i64::MAX);
    if unsettled > 0 {
        return Err(Busy::UnsettledEffects(unsettled));
    }
    let leases = tx
        .rows::<v1::Lease>()
        .values()
        .filter(|lease| lease.holder_id == agent_id)
        .count();
    if leases > 0 {
        return Err(Busy::Leases(leases));
    }
    let approvals = tx
        .rows::<v1::OwnerRequest>()
        .values()
        .filter(|request| request.source_id == agent_id && request.resolution.is_none())
        .count();
    if approvals > 0 {
        return Err(Busy::PendingApprovals(approvals));
    }
    let commands = tx
        .rows::<v1::OwnedProcess>()
        .values()
        .filter(|process| {
            process.agent_id == agent_id
                && !ref_id(&process.r#ref).starts_with(SESSION_PROCESS_PREFIX)
        })
        .count();
    if commands > 0 {
        return Err(Busy::BackgroundCommands(commands));
    }
    Ok(())
}

/// Claimed dispatches holding `key`'s session: a matching or session-less authorization blocks; an unreadable outbox fails closed.
pub fn dispatch_quiescence(tx: &Tx, key: &SessionKey) -> Result<(), Busy> {
    let claimed = crate::mission::claimed_dispatch_keys(tx.sql, &key.agent_id)
        .map(|keys| {
            keys.iter()
                .filter(|claimed| claimed.as_ref().is_none_or(|claimed| claimed == key))
                .count()
        })
        .unwrap_or(usize::MAX);
    match claimed {
        0 => Ok(()),
        count => Err(Busy::DispatchClaimed(count)),
    }
}

/// Outcome recorded for agent effects whose session process died before settling them.
pub const INTERRUPTED_EFFECT_OUTCOME: &str = "interrupted:session_process_exited";

/// Claimed effects attributable to `key`'s session; `None` when another session of the agent may own them.
pub fn attributable_claims(tx: &Tx, key: &SessionKey) -> Result<Option<Vec<String>>, StoreError> {
    let claims: Vec<String> = {
        let mut stmt = tx.sql.prepare(
            "SELECT effect_key FROM effect_ledger WHERE target_kind = 'agents' AND target_id = ?1 AND state = 'claimed' ORDER BY effect_key",
        )?;
        stmt.query_map(params![key.agent_id], |row| row.get(0))?
            .collect::<Result<_, _>>()?
    };
    // Claims carry no session column yet, so only an agent's sole session can own them.
    let sole_session = list_for_agent(tx.sql, &key.agent_id)?
        .iter()
        .all(|handle| handle.key == *key);
    Ok((claims.is_empty() || sole_session).then_some(claims))
}

/// Settles `key`'s attributable claims as interrupted; `None` (nothing settled) when attribution is ambiguous.
pub fn settle_interrupted_effects(
    tx: &mut Tx,
    key: &SessionKey,
    observation_id: &str,
) -> Result<Option<Vec<String>>, StoreError> {
    let Some(keys) = attributable_claims(tx, key)? else {
        return Ok(None);
    };
    for effect_key in &keys {
        crate::plan_engine::settle_effect(
            tx,
            effect_key,
            observation_id,
            INTERRUPTED_EFFECT_OUTCOME,
        )
        .map_err(|rejection| StoreError::Effect(format!("{effect_key}: {rejection:?}")))?;
    }
    Ok(Some(keys))
}

/// Why an agent's session must not be launched, resumed or fed now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeFence {
    Stopped,
    Paused,
    /// The agent holds a REVOKING lease (H6): it may start no process and take no new turn.
    Revoking,
}

/// The Stop, lease-revocation or Pause fence on `agent_id`'s session, if any; every claim, launch and delivery checks it.
pub fn resume_fence(tx: &Tx, agent_id: &str) -> Option<ResumeFence> {
    let stopped = tx
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| agent.state)
        .is_some_and(|state| state == v1::AgentState::Stopped as i32)
        || tx
            .internal_ref()
            .agents
            .get(agent_id)
            .is_some_and(|meta| meta.explicit_stop);
    if stopped {
        return Some(ResumeFence::Stopped);
    }
    if crate::process::admission_fenced(tx.state(), agent_id) {
        return Some(ResumeFence::Revoking);
    }
    let mission_id = crate::mission::mission_of_agent(tx.state(), agent_id)?;
    tx.get::<v1::Mission>(&mission_id)
        .filter(|mission| crate::mission::pause_phase(mission) != v1::PausePhase::Live)
        .map(|_| ResumeFence::Paused)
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

impl From<ResumeFence> for DispatchBlock {
    fn from(fence: ResumeFence) -> Self {
        match fence {
            ResumeFence::Stopped => Self::Stopped,
            ResumeFence::Paused => Self::Paused,
            ResumeFence::Revoking => Self::AdmissionFenced,
        }
    }
}

/// What a claim transaction proved; `key` is `None` when the live pin has no session row (or there is no pin).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchAuthorization {
    pub agent_id: String,
    pub key: Option<SessionKey>,
    pub turn_gen: u64,
    pub pin_gen: u64,
    /// The live session's `session_gen`; 0 when `key` is `None`.
    pub session_gen: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchCheck {
    Authorized(DispatchAuthorization),
    /// The live pin's session is hibernated, hibernating or resuming; resume `key`, then re-check.
    Cold(SessionKey),
    Blocked(DispatchBlock),
}

/// The open session of the agent's live pin `(agent, route.harness_key, *, account_key)`; `None` without one.
pub fn live_session(tx: &Tx, agent_id: &str) -> Result<Option<SessionHandle>, DispatchBlock> {
    let Some(pin) = tx.get::<v1::Pin>(agent_id) else {
        return Ok(None);
    };
    let harness_key = pin
        .route
        .as_ref()
        .map(|route| route.harness_key.clone())
        .unwrap_or_default();
    let mut matching = query(
        tx.sql,
        "WHERE agent_id = ?1 AND harness_key = ?2 AND account_key = ?3 AND state != 'closed'",
        vec![
            Value::Text(agent_id.to_owned()),
            Value::Text(harness_key),
            Value::Text(pin.account_key.clone()),
        ],
    )
    .map_err(|error| DispatchBlock::ResumeFailed {
        reason: error.to_string(),
    })?;
    match matching.len() {
        0 | 1 => Ok(matching.pop()),
        _ => Err(DispatchBlock::AmbiguousSession),
    }
}

/// Stop/Pause, the turn fence and the live pin's session: the one snapshot both the claim gate and delivery revalidation read.
fn dispatch_snapshot(
    tx: &Tx,
    agent_id: &str,
) -> Result<(TurnFence, Option<SessionHandle>), DispatchBlock> {
    if let Some(fence) = resume_fence(tx, agent_id) {
        return Err(fence.into());
    }
    Ok((turn_fence(tx, agent_id), live_session(tx, agent_id)?))
}

/// The dispatch gate, evaluated inside the transaction that claims the agent's work.
pub fn check_dispatch(tx: &Tx, agent_id: &str) -> DispatchCheck {
    let (turn, session) = match dispatch_snapshot(tx, agent_id) {
        Ok(snapshot) => snapshot,
        Err(block) => return DispatchCheck::Blocked(block),
    };
    let authorized = |key: Option<SessionKey>, session_gen| {
        DispatchCheck::Authorized(DispatchAuthorization {
            agent_id: agent_id.to_owned(),
            key,
            turn_gen: turn.turn_gen,
            pin_gen: turn.pin_gen,
            session_gen,
        })
    };
    match session {
        None => authorized(None, 0),
        Some(handle) => match handle.state {
            HandleState::Warm => authorized(Some(handle.key), handle.session_gen),
            HandleState::Closed => authorized(None, 0),
            HandleState::Hibernated | HandleState::Hibernating | HandleState::Resuming => {
                DispatchCheck::Cold(handle.key)
            }
            HandleState::RecoveryHold => DispatchCheck::Blocked(DispatchBlock::RecoveryHold),
        },
    }
}

/// Immediately before delivering a turn: the claim's fences still hold and `key` is the live pin's warm session at `session_gen`, running exactly `launch`.
pub fn revalidate_delivery(
    tx: &Tx,
    auth: &DispatchAuthorization,
    key: &SessionKey,
    session_gen: i64,
    launch: &SessionLaunch,
) -> Result<(), DispatchBlock> {
    let (turn, live) = dispatch_snapshot(tx, &auth.agent_id)?;
    let claimed_key_moved = auth.key.as_ref().is_some_and(|claimed| claimed != key);
    if turn.turn_gen != auth.turn_gen || turn.pin_gen != auth.pin_gen || claimed_key_moved {
        return Err(DispatchBlock::FenceMoved);
    }
    match live {
        Some(handle)
            if handle.key == *key
                && handle.state == HandleState::Warm
                && handle.session_gen == session_gen
                && handle.session_bind_token.as_deref() == Some(&launch.session_bind_token)
                && handle.external_session_id.as_deref() == Some(&launch.external_session_id) =>
        {
            Ok(())
        }
        Some(handle) if handle.key == *key && handle.state == HandleState::RecoveryHold => {
            Err(DispatchBlock::RecoveryHold)
        }
        _ => Err(DispatchBlock::FenceMoved),
    }
}

/// Re-runs `check_dispatch` at runtime dispatch; anything but the identical authorization blocks.
pub fn revalidate_dispatch(tx: &Tx, auth: &DispatchAuthorization) -> Result<(), DispatchBlock> {
    match check_dispatch(tx, &auth.agent_id) {
        DispatchCheck::Authorized(now) if now == *auth => Ok(()),
        DispatchCheck::Authorized(_) | DispatchCheck::Cold(_) => Err(DispatchBlock::FenceMoved),
        DispatchCheck::Blocked(block) => Err(block),
    }
}

/// An outbox row as the worker holds it: `intent_key` claimed at `claim_generation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxClaim {
    pub intent_key: String,
    pub claim_generation: u64,
}

/// A restart row's outbox state, claim generation and envelopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartRow {
    pub state: String,
    pub claim_generation: u64,
    pub envelopes: RestartEnvelopes,
    /// The exact handle `commit_retired` left behind; only it may be relaunched.
    pub retired_source: Option<RetiredSource>,
    pub safe_restart_gen: Option<u64>,
}

const ENVELOPE_RETIRED_SOURCE: &str = "retired_source";

/// The `hibernated` row a restart's retire committed, stored beside the restart payload.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RetiredSource {
    pub harness_key: String,
    pub provider_key: String,
    pub account_key: String,
    pub session_gen: i64,
    pub process_gen: i64,
}

impl RetiredSource {
    fn of(handle: &SessionHandle) -> Self {
        Self {
            harness_key: handle.key.harness_key.clone(),
            provider_key: handle.key.provider_key.clone(),
            account_key: handle.key.account_key.clone(),
            session_gen: handle.session_gen,
            process_gen: handle.process_gen,
        }
    }

    /// Whether `handle` is still exactly this retired source: same session, generations, and no native context.
    pub fn is(&self, handle: &SessionHandle) -> bool {
        handle.state == HandleState::Hibernated
            && handle.external_session_id.is_none()
            && *self == Self::of(handle)
    }
}

impl RestartRow {
    fn is_open(&self) -> bool {
        matches!(self.state.as_str(), "pending" | "claimed")
    }

    fn progress(&self) -> RestartProgress {
        self.envelopes.progress.clone().unwrap_or_default()
    }

    fn matches_origin(&self, expected: TurnFence) -> bool {
        self.envelopes.origin.is_some_and(|recorded| {
            recorded == expected
                || (recorded.pin_gen == expected.pin_gen
                    && self.safe_restart_gen == Some(expected.turn_gen))
        })
    }
}

pub fn restart_row(tx: &Tx, intent_key: &str) -> Result<Option<RestartRow>, StoreError> {
    let row = tx.sql.query_row(
        "SELECT state, claim_generation, payload FROM outbox WHERE intent_key = ?1",
        params![intent_key],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                crate::storage::blob_payload(row, 2)?,
            ))
        },
    );
    let (state, claim_generation, payload) = match row {
        Ok(row) => row,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let unreadable = || StoreError::UnreadableRestart(intent_key.to_owned());
    let payload = payload.ok_or_else(unreadable)?;
    let envelopes = serde_json::from_slice(&payload).map_err(|_| unreadable())?;
    Ok(Some(RestartRow {
        state,
        claim_generation: claim_generation.max(0) as u64,
        envelopes,
        retired_source: crate::mission::envelope(&payload, ENVELOPE_RETIRED_SOURCE),
        safe_restart_gen: crate::mission::envelope(&payload, crate::mission::ENVELOPE_SAFE_RESTART),
    }))
}

const UNREADABLE_RESTART: &str = "unreadable restart payload";

/// Holds `key`'s session for the Owner with the unreadable restart row recorded as the diagnostic, in one tx.
pub fn hold_unreadable_restart(
    tx: &mut Tx,
    key: &SessionKey,
    intent_key: &str,
) -> Result<(), StoreError> {
    tx.internal()
        .uncertain_outbox_intents
        .insert(intent_key.to_owned(), UNREADABLE_RESTART.to_owned());
    let Some(handle) = load(tx.sql, key)? else {
        return Ok(());
    };
    if handle.state != HandleState::RecoveryHold {
        hold_for_recovery(tx, key, handle.fence())?;
    }
    Ok(())
}

/// The Owner's close of `agent_id`'s open restart rows that no longer decode, after its runtime's exit was proven.
pub fn close_unreadable_restarts(tx: &mut Tx, agent_id: &str) -> Result<Vec<String>, StoreError> {
    let keys: Vec<String> = {
        let mut stmt = tx.sql.prepare(
            "SELECT intent_key FROM outbox WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2 AND state != 'done'",
        )?;
        stmt.query_map(
            params![crate::mission::OUTBOX_KIND_RESTART_AGENT, agent_id],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?
    };
    let mut closed = Vec::new();
    for intent_key in keys {
        if !matches!(
            restart_row(tx, &intent_key),
            Err(StoreError::UnreadableRestart(_))
        ) {
            continue;
        }
        tx.sql.execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND state != 'done'",
            params![intent_key],
        )?;
        tx.internal().uncertain_outbox_intents.remove(&intent_key);
        tracing::warn!(%intent_key, "owner closed an unreadable restart row");
        closed.push(intent_key);
    }
    Ok(closed)
}

/// The retired source a `resuming` reservation was taken from: some restart of its agent recorded exactly its key and process gen one session gen below it.
pub fn reserved_retired_source(
    tx: &Tx,
    reserved: &SessionHandle,
) -> Result<Option<RetiredSource>, StoreError> {
    if reserved.state != HandleState::Resuming {
        return Ok(None);
    }
    let source = RetiredSource {
        session_gen: reserved.session_gen - 1,
        ..RetiredSource::of(reserved)
    };
    let keys: Vec<String> = {
        let mut stmt = tx.sql.prepare(
            "SELECT intent_key FROM outbox WHERE kind IN (?1, ?2, ?3) AND target_kind = 'agents' AND target_id = ?4",
        )?;
        stmt.query_map(
            params![
                crate::mission::OUTBOX_KIND_RESTART_AGENT,
                crate::mission::OUTBOX_KIND_SEND,
                crate::mission::OUTBOX_KIND_STEER,
                reserved.key.agent_id
            ],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?
    };
    for intent_key in keys {
        if restart_row(tx, &intent_key)?.and_then(|row| row.retired_source) == Some(source.clone())
        {
            return Ok(Some(source));
        }
    }
    Ok(None)
}

/// A reservation that provably launched nothing: `pre_spawn` (so `spawning`, the only point the bind token leaves the daemon, never committed), no recorded launch, no process.
fn proven_unstarted(tx: &Tx, handle: &SessionHandle) -> bool {
    handle.state == HandleState::Resuming
        && handle.launch_marker == LaunchMarker::PreSpawn
        && handle.external_session_id.is_none()
        && handle.process_group_token.is_none()
        && session_process(tx, &handle.key).is_none()
}

fn stamp_progress_in(
    tx: &Tx,
    claim: &OutboxClaim,
    progress: &RestartProgress,
    states: &[&str],
) -> Result<(), StoreError> {
    stamp_envelope_in(
        tx,
        claim,
        crate::mission::ENVELOPE_PROGRESS,
        progress,
        states,
    )
}

/// Writes envelope `field` onto the restart row only while it is in one of `states` at `claim.claim_generation`.
fn stamp_envelope_in<T: serde::Serialize>(
    tx: &Tx,
    claim: &OutboxClaim,
    field: &str,
    entry: &T,
    states: &[&str],
) -> Result<(), StoreError> {
    let moved = || StoreError::Blocked(DispatchBlock::FenceMoved);
    let row = restart_row(tx, &claim.intent_key)?.ok_or_else(moved)?;
    if row.claim_generation != claim.claim_generation || !states.contains(&row.state.as_str()) {
        return Err(moved());
    }
    let payload: Vec<u8> = tx.sql.query_row(
        "SELECT payload FROM outbox WHERE intent_key = ?1",
        params![claim.intent_key],
        |row| row.get(0),
    )?;
    let bytes = crate::mission::with_envelope(&payload, field, entry).map_err(|rejection| {
        StoreError::Corrupt(format!("restart {}: {rejection:?}", claim.intent_key))
    })?;
    let changed = tx.sql.execute(
        "UPDATE outbox SET payload = ?3 WHERE intent_key = ?1 AND claim_generation = ?2",
        params![claim.intent_key, claim.claim_generation as i64, bytes],
    )?;
    match changed {
        0 => Err(moved()),
        _ => Ok(()),
    }
}

/// Persists `progress` on the restart row; refused unless the row is still `claimed` at `claim.claim_generation`.
pub fn stamp_progress(
    tx: &Tx,
    claim: &OutboxClaim,
    progress: &RestartProgress,
) -> Result<(), StoreError> {
    stamp_progress_in(tx, claim, progress, &["claimed"])
}

fn advance_phase(
    tx: &Tx,
    claim: &OutboxClaim,
    phase: RestartPhase,
    states: &[&str],
) -> Result<(), StoreError> {
    let current = restart_row(tx, &claim.intent_key)?
        .map(|row| row.progress())
        .unwrap_or_default();
    stamp_progress_in(tx, claim, &RestartProgress { phase, ..current }, states)
}

/// The final gate before `deliver_turn`, in one tx: `revalidate_delivery`, the claim still held, `attempt` recorded `Reserved`, and an optional restart progress stamp.
/// A non-restart claim refused by a fence or hold is requeued in this tx (`Ok(Err)`): nothing was delivered, and that proof must survive a restart.
#[allow(clippy::too_many_arguments)]
pub fn reserve_delivery(
    tx: &mut Tx,
    auth: &DispatchAuthorization,
    key: &SessionKey,
    session_gen: i64,
    launch: &SessionLaunch,
    claim: &OutboxClaim,
    attempt: ActiveAttempt,
    progress: Option<&RestartProgress>,
) -> Result<Result<(), DispatchBlock>, StoreError> {
    let refused = match revalidate_delivery(tx, auth, key, session_gen, launch) {
        Err(block) => Some(block),
        Ok(()) if agent_has_recovery_hold(tx, &key.agent_id)? => Some(DispatchBlock::RecoveryHold),
        Ok(()) => None,
    };
    if let Some(block) = refused {
        return refuse_reservation(tx, claim, progress, block);
    }
    let names_this_session = attempt.intent_key == claim.intent_key
        && attempt.phase == AttemptPhase::Reserved
        && attempt.session_gen == session_gen
        && attempt.session_bind_token == launch.session_bind_token
        && attempt.key.harness_key == key.harness_key
        && attempt.key.provider_key == key.provider_key
        && attempt.key.account_key == key.account_key;
    if !names_this_session {
        return Err(StoreError::Corrupt(format!(
            "reserved attempt {:?} does not name the delivery it guards",
            attempt.intent_key
        )));
    }
    let claimed: bool = tx.sql.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox WHERE intent_key = ?1 AND state = 'claimed' AND claim_generation = ?2)",
        params![claim.intent_key, claim.claim_generation as i64],
        |row| row.get(0),
    )?;
    let other_open = tx
        .internal_ref()
        .agents
        .get(&key.agent_id)
        .and_then(|meta| meta.active_attempt.as_ref())
        .is_some_and(|open| open.intent_key != attempt.intent_key);
    if !claimed {
        return Err(StoreError::Blocked(DispatchBlock::FenceMoved));
    }
    if other_open {
        return refuse_reservation(tx, claim, progress, DispatchBlock::FenceMoved);
    }
    if let Some(progress) = progress {
        stamp_progress(tx, claim, progress)?;
    }
    crate::mission::stamp_delivery_reserved(tx, &claim.intent_key, claim.claim_generation)
        .map_err(|rejection| StoreError::Corrupt(format!("reservation stamp: {rejection:?}")))?;
    let meta = tx
        .internal()
        .agents
        .get_mut(&key.agent_id)
        .ok_or_else(|| StoreError::Corrupt(format!("agent {} has no meta", key.agent_id)))?;
    meta.active_attempt = Some(attempt);
    Ok(Ok(()))
}

/// A refused reservation: a restart rolls back to its durable progress; any other claim goes back to `pending` in this tx.
fn refuse_reservation(
    tx: &mut Tx,
    claim: &OutboxClaim,
    progress: Option<&RestartProgress>,
    block: DispatchBlock,
) -> Result<Result<(), DispatchBlock>, StoreError> {
    if progress.is_some() {
        return Err(StoreError::Blocked(block));
    }
    crate::mission::requeue_claim(tx, &claim.intent_key, claim.claim_generation)
        .map_err(|rejection| StoreError::Corrupt(format!("requeue refused: {rejection:?}")))?;
    Ok(Err(block))
}

/// The agent's open attempt if it was delivered to `handle`'s session at its current `session_gen`.
/// Whether a turn may still be open on `key`'s session: the agent's open attempt names it at any generation, or a
/// Stop's cancel row is unresolved. Its binding is the only route to that turn's terminal, so no teardown may run.
pub fn turn_open_on(tx: &Tx, key: &SessionKey) -> Result<bool, StoreError> {
    Ok(attempt_on(tx, key).is_some() || cancelling(tx, &key.agent_id)?)
}

fn attempt_on<'t>(tx: &'t Tx, key: &SessionKey) -> Option<&'t ActiveAttempt> {
    tx.internal_ref()
        .agents
        .get(&key.agent_id)
        .and_then(|meta| meta.active_attempt.as_ref())
        .filter(|attempt| {
            attempt.key.harness_key == key.harness_key
                && attempt.key.provider_key == key.provider_key
                && attempt.key.account_key == key.account_key
        })
}

fn cancelling(tx: &Tx, agent_id: &str) -> Result<bool, StoreError> {
    Ok(tx.sql.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2 AND state != 'done')",
        params![crate::mission::OUTBOX_KIND_CANCEL_TURN, agent_id],
        |row| row.get(0),
    )?)
}

/// `agent_id`'s open attempt when boot proved its in-process runtime died with the earlier daemon that reserved it.
pub fn boot_absent_attempt(tx: &Tx, agent_id: &str, instance: &str) -> Option<ActiveAttempt> {
    let meta = tx.internal_ref().agents.get(agent_id)?;
    let open = meta.active_attempt.as_ref()?;
    (meta.boot_absence.as_ref() == Some(open)
        && meta
            .attempt_daemon
            .as_ref()
            .is_none_or(|stamp| stamp.names(open) && stamp.instance != instance))
    .then(|| open.clone())
}

/// What proves an earlier legacy UUID or procfs-less daemon instance has handed off and can no longer run in-process turns.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum HandoffProof {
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
pub(crate) struct VerifiedHandoff {
    pub from_instance: String,
    pub proof: HandoffProof,
}

impl VerifiedHandoff {
    pub(crate) fn verifiably_gone(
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

const DAEMON_HANDOFF_META_PREFIX: &str = "daemon_handoff:";

fn write_handoff_meta(tx: &mut Tx, handoff: &VerifiedHandoff) -> Result<(), StoreError> {
    let key = format!("{DAEMON_HANDOFF_META_PREFIX}{}", handoff.from_instance);
    let value = serde_json::to_string(handoff)
        .map_err(|error| StoreError::Corrupt(format!("verified handoff encode: {error}")))?;
    tx.sql.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// Authorized self-attestation: binds this live daemon's own legacy UUID instance to its own verified native `DaemonInstance`.
pub(crate) fn record_self_process_handoff(
    tx: &mut Tx,
    self_instance: &str,
    bound_process: &str,
) -> Result<(), StoreError> {
    if !crate::daemon::DaemonInstance::is_legacy_uuid(self_instance)
        || crate::daemon::DaemonInstance::parse(bound_process).is_none()
    {
        return Err(StoreError::Corrupt(
            "process handoff requires a legacy UUID self_instance and parseable DaemonInstance"
                .into(),
        ));
    }
    write_handoff_meta(
        tx,
        &VerifiedHandoff {
            from_instance: self_instance.to_owned(),
            proof: HandoffProof::Process(bound_process.to_owned()),
        },
    )
}

/// Authorized self-attestation: recorded strictly by `Hibernator::drain` for `self_instance` after terminating its own in-process sessions.
pub(crate) fn record_self_clean_drain(tx: &mut Tx, self_instance: &str) -> Result<(), StoreError> {
    if self_instance.is_empty() {
        return Err(StoreError::Corrupt(
            "clean drain handoff requires a non-empty self_instance".into(),
        ));
    }
    write_handoff_meta(
        tx,
        &VerifiedHandoff {
            from_instance: self_instance.to_owned(),
            proof: HandoffProof::CleanDrain,
        },
    )
}

/// Authorized boot observation: write-once `ObservedBoot` for a pre-upgrade legacy UUID stamp that has no handoff yet.
fn observe_legacy_boot(
    tx: &mut Tx,
    legacy_instance: &str,
    boot_id: &str,
) -> Result<(), StoreError> {
    if !crate::daemon::DaemonInstance::is_legacy_uuid(legacy_instance) || boot_id.is_empty() {
        return Ok(());
    }
    if load_verified_handoff(tx, legacy_instance)?.is_some() {
        return Ok(());
    }
    write_handoff_meta(
        tx,
        &VerifiedHandoff {
            from_instance: legacy_instance.to_owned(),
            proof: HandoffProof::ObservedBoot(boot_id.to_owned()),
        },
    )
}

/// Loads a recorded verified handoff for `instance`; unreadable records fail closed as `None`.
pub(crate) fn load_verified_handoff(
    tx: &Tx,
    instance: &str,
) -> Result<Option<VerifiedHandoff>, StoreError> {
    if instance.is_empty() {
        return Ok(None);
    }
    let key = format!("{DAEMON_HANDOFF_META_PREFIX}{instance}");
    let raw: Option<String> = rusqlite::OptionalExtension::optional(tx.sql.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get(0),
    ))?;
    Ok(raw.and_then(|json| {
        serde_json::from_str::<VerifiedHandoff>(&json)
            .ok()
            .filter(|handoff| handoff.from_instance == instance)
    }))
}

/// True when `stamped` is directly verifiably gone OR has a verified handoff whose proof holds.
pub fn instance_or_handoff_gone(
    tx: &Tx,
    stamped: &str,
    current_instance: &str,
    gone: &dyn Fn(&str) -> bool,
    current_boot_id: Option<&str>,
) -> bool {
    if stamped.is_empty() || stamped == current_instance {
        return false;
    }
    if gone(stamped) {
        return true;
    }
    load_verified_handoff(tx, stamped)
        .ok()
        .flatten()
        .is_some_and(|handoff| handoff.verifiably_gone(current_instance, gone, current_boot_id))
}

/// The one absence rule: a stamp naming `open`, reserved on an in-process runtime by a daemon process verifiably
/// gone (directly or via a verified handoff); a same-process stamp never, since only this process's runtime could say
/// it holds no such turn. An unstamped (pre-upgrade) attempt counts only when `unstamped_gone`.
fn runtime_died_with_earlier_daemon(
    tx: &Tx,
    open: &ActiveAttempt,
    stamp: Option<&crate::state::AttemptDaemon>,
    current_instance: &str,
    gone: &dyn Fn(&str) -> bool,
    current_boot_id: Option<&str>,
    unstamped_gone: bool,
) -> bool {
    match stamp {
        Some(stamp) => {
            stamp.names(open)
                && stamp.in_process
                && instance_or_handoff_gone(
                    tx,
                    &stamp.instance,
                    current_instance,
                    gone,
                    current_boot_id,
                )
        }
        None => unstamped_gone,
    }
}

/// The boot-absent attempt when it is the only turn that may be open on `key`'s session (no Stop cancel unresolved).
pub fn boot_absent_turn_on(
    tx: &Tx,
    key: &SessionKey,
    instance: &str,
) -> Result<Option<ActiveAttempt>, StoreError> {
    if attempt_on(tx, key).is_none() || cancelling(tx, &key.agent_id)? {
        return Ok(None);
    }
    Ok(boot_absent_attempt(tx, &key.agent_id, instance))
}

/// What the Owner's cold recovery of `key`'s session settles once its runtime is proven gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerSettles {
    /// The open attempt that ends interrupted with the release.
    pub attempt: Option<ActiveAttempt>,
    /// Owner-held unreadable Stop cancel rows, each naming that attempt (or none is open) by durable identity.
    pub held_cancels: Vec<String>,
    /// True when the stamped in-process daemon is already verifiably gone (or boot-absent); false when owning-adapter termination is still required.
    pub process_exit_proven: bool,
}

/// What may still be open on `key`'s session that the Owner's proven exit settles: a boot-absent attempt, a Stop's
/// unreadable cancel (only by its key naming the open attempt, and for an in-process stamp only when this daemon or a
/// verifiably-gone daemon owns it), or an in-process attempt this daemon reserved or whose daemon is verifiably gone.
pub fn owner_settles_on(
    tx: &Tx,
    key: &SessionKey,
    instance: &str,
    gone: &dyn Fn(&str) -> bool,
    current_boot_id: Option<&str>,
) -> Result<Option<OwnerSettles>, StoreError> {
    if let Some(absent) = boot_absent_turn_on(tx, key, instance)? {
        return Ok(Some(OwnerSettles {
            attempt: Some(absent),
            held_cancels: Vec::new(),
            process_exit_proven: true,
        }));
    }
    let open = attempt_on(tx, key).cloned();
    let stamp = tx
        .internal_ref()
        .agents
        .get(&key.agent_id)
        .and_then(|meta| meta.attempt_daemon.as_ref());
    let cancels = crate::mission::unresolved_cancels(tx, &key.agent_id)
        .map_err(|rejection| StoreError::Corrupt(format!("{rejection:?}")))?;
    if !cancels.is_empty() {
        // A readable cancel resolves through its own worker; the agent's attempt may run on another session.
        let agent_attempt = tx
            .internal_ref()
            .agents
            .get(&key.agent_id)
            .and_then(|meta| meta.active_attempt.as_ref());
        let names = |cancel: &str| match agent_attempt {
            Some(attempt) => {
                open.is_some() && cancel == crate::mission::cancel_intent_key(&attempt.intent_key)
            }
            None => true,
        };
        if !cancels.iter().all(|(cancel, held)| *held && names(cancel)) {
            return Ok(None);
        }
        let process_exit_proven = match (&open, stamp) {
            (Some(attempt), Some(stamp)) if stamp.names(attempt) && stamp.in_process => {
                let stamped_gone =
                    instance_or_handoff_gone(tx, &stamp.instance, instance, gone, current_boot_id);
                if stamp.instance != instance && !stamped_gone {
                    return Ok(None);
                }
                stamped_gone
            }
            (Some(attempt), None) => {
                boot_absent_attempt(tx, &key.agent_id, instance).as_ref() == Some(attempt)
            }
            _ => false,
        };
        return Ok(Some(OwnerSettles {
            attempt: open,
            held_cancels: cancels.into_iter().map(|(cancel, _)| cancel).collect(),
            process_exit_proven,
        }));
    }
    let Some(open) = open else {
        return Ok(None);
    };
    Ok(stamp
        .filter(|stamp| stamp.names(&open) && stamp.in_process)
        .and_then(|stamp| {
            let stamped_gone =
                instance_or_handoff_gone(tx, &stamp.instance, instance, gone, current_boot_id);
            (stamp.instance == instance || stamped_gone).then_some(OwnerSettles {
                attempt: Some(open),
                held_cancels: Vec::new(),
                process_exit_proven: stamped_gone,
            })
        }))
}

/// Consumes the boot absence proof of exactly `attempt`; `false` when it no longer holds.
pub fn take_boot_absence(
    tx: &mut Tx,
    agent_id: &str,
    attempt: &ActiveAttempt,
    instance: &str,
) -> bool {
    if boot_absent_attempt(tx, agent_id, instance).as_ref() != Some(attempt) {
        return false;
    }
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.boot_absence = None;
    }
    true
}

/// Records the daemon `instance` reserving `attempt`, in its reservation tx.
pub fn record_attempt_daemon(
    tx: &mut Tx,
    agent_id: &str,
    attempt: &ActiveAttempt,
    instance: &str,
    in_process: bool,
) {
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.attempt_daemon = Some(crate::state::AttemptDaemon {
            intent_key: attempt.intent_key.clone(),
            turn_id: attempt.turn_id.clone(),
            turn_generation: attempt.turn_generation,
            instance: instance.to_owned(),
            in_process,
        });
    }
}

/// True when `agent_id` has no open turn/cancel and its last recorded in-process daemon (if any) is verifiably gone.
pub fn idle_in_process_gone(
    tx: &Tx,
    agent_id: &str,
    current_instance: &str,
    gone: &dyn Fn(&str) -> bool,
    fresh_boot: bool,
    current_boot_id: Option<&str>,
) -> bool {
    if !fresh_boot {
        return false;
    }
    match tx
        .internal_ref()
        .agents
        .get(agent_id)
        .and_then(|meta| meta.attempt_daemon.as_ref())
    {
        Some(stamp) => {
            stamp.in_process
                && instance_or_handoff_gone(
                    tx,
                    &stamp.instance,
                    current_instance,
                    gone,
                    current_boot_id,
                )
        }
        None => true,
    }
}

/// Boot: every open attempt reserved on an in-process runtime by a daemon process verifiably `gone` (directly or via a
/// verified handoff) is proven absent; the registry's in-process harnesses (`harness_keys`) classify unstamped
/// pre-upgrade attempts, only on a `fresh_boot`. Pre-upgrade legacy UUID stamps with no handoff record a write-once
/// `ObservedBoot` so a later OS reboot proves them gone.
pub fn record_boot_absence(
    tx: &mut Tx,
    harness_keys: &std::collections::BTreeSet<String>,
    current_instance: &str,
    gone: &dyn Fn(&str) -> bool,
    fresh_boot: bool,
    current_boot_id: Option<&str>,
) {
    if let Some(boot_id) = current_boot_id {
        let legacy_stamps: Vec<String> = tx
            .internal_ref()
            .agents
            .values()
            .filter_map(|meta| {
                let open = meta.active_attempt.as_ref()?;
                let stamp = meta.attempt_daemon.as_ref()?;
                (stamp.names(open)
                    && stamp.in_process
                    && stamp.instance != current_instance
                    && crate::daemon::DaemonInstance::is_legacy_uuid(&stamp.instance))
                .then(|| stamp.instance.clone())
            })
            .collect();
        for legacy_instance in legacy_stamps {
            let _ = observe_legacy_boot(tx, &legacy_instance, boot_id);
        }
    }
    let updates: Vec<(String, Option<ActiveAttempt>)> = tx
        .internal_ref()
        .agents
        .iter()
        .map(|(agent_id, meta)| {
            let proven = meta
                .active_attempt
                .as_ref()
                .filter(|open| {
                    runtime_died_with_earlier_daemon(
                        tx,
                        open,
                        meta.attempt_daemon.as_ref(),
                        current_instance,
                        gone,
                        current_boot_id,
                        fresh_boot && harness_keys.contains(&open.key.harness_key),
                    )
                })
                .cloned();
            (agent_id.clone(), proven)
        })
        .collect();
    for (agent_id, proven) in updates {
        if let Some(meta) = tx.internal().agents.get_mut(&agent_id)
            && meta.boot_absence != proven
        {
            meta.boot_absence = proven;
        }
    }
}

/// Whether the Owner asked to recover `key`'s current hold instance; only that request's cold commit may release it.
pub fn owner_request_pending(tx: &Tx, key: &SessionKey) -> bool {
    session_hold_id(tx, key).is_some_and(|hold_id| {
        tx.internal_ref()
            .agents
            .get(&key.agent_id)
            .is_some_and(|meta| {
                meta.owner_recovery
                    .iter()
                    .any(|request| request.hold_id == hold_id)
            })
    })
}

pub fn open_attempt_on(tx: &Tx, handle: &SessionHandle) -> Option<ActiveAttempt> {
    tx.internal_ref()
        .agents
        .get(&handle.key.agent_id)?
        .active_attempt
        .clone()
        .filter(|attempt| {
            attempt.session_gen == handle.session_gen
                && attempt.key.harness_key == handle.key.harness_key
                && attempt.key.provider_key == handle.key.provider_key
                && attempt.key.account_key == handle.key.account_key
        })
}

/// Whether the restart `intent_key` may still discard native context at boot (#4): open, its origin is the agent's live turn and pin, its rotation (if any) is the applied one, and no Stop or Pause.
pub fn restart_still_current(
    tx: &Tx,
    agent_id: &str,
    intent_key: &str,
) -> Result<bool, StoreError> {
    let Some(row) = restart_row(tx, intent_key)? else {
        return Ok(false);
    };
    if !row.is_open() || !row.matches_origin(turn_fence(tx, agent_id)) {
        return Ok(false);
    }
    if matches!(
        resume_fence(tx, agent_id),
        Some(ResumeFence::Stopped | ResumeFence::Paused)
    ) {
        return Ok(false);
    }
    let Some(rotation) = &row.envelopes.rotation else {
        return Ok(true);
    };
    Ok(tx
        .internal_ref()
        .agents
        .get(agent_id)
        .and_then(|meta| meta.rotation.as_ref())
        .is_some_and(|intent| {
            intent.rotation_gen == rotation.rotation_gen
                && intent.state == crate::state::RotationState::Applied
        }))
}

/// The open rotation restart whose recorded source is exactly `handle` (full identity, not generation alone) and has not retired it yet.
pub fn pending_retire_of(tx: &Tx, handle: &SessionHandle) -> Result<Option<String>, StoreError> {
    let keys: Vec<String> = {
        let mut stmt = tx.sql.prepare(
            "SELECT intent_key FROM outbox WHERE kind = ?1 AND target_kind = 'agents' AND target_id = ?2 AND state IN ('pending', 'claimed') ORDER BY created_cursor ASC",
        )?;
        stmt.query_map(
            params![
                crate::mission::OUTBOX_KIND_RESTART_AGENT,
                handle.key.agent_id
            ],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?
    };
    for intent_key in keys {
        let Some(row) = restart_row(tx, &intent_key)? else {
            continue;
        };
        let targets_next = row.envelopes.rotation.as_ref().is_some_and(|rotation| {
            crate::mission::rotation::is_rotation_source(
                tx,
                rotation,
                &handle.key,
                handle.session_gen,
            )
        });
        let unretired = matches!(
            row.progress().phase,
            RestartPhase::Planned | RestartPhase::Retiring
        );
        if targets_next
            && unretired
            && restart_still_current(tx, &handle.key.agent_id, &intent_key)?
        {
            return Ok(Some(intent_key));
        }
    }
    Ok(None)
}

/// Whether `key` may be (re)launched now: no Stop/Pause, the turn unmoved since `turn`, and `key` is the live pin's.
pub fn launch_fence(tx: &Tx, key: &SessionKey, turn: TurnFence) -> Result<(), DispatchBlock> {
    if let Some(fence) = resume_fence(tx, &key.agent_id) {
        return Err(fence.into());
    }
    if agent_has_recovery_hold(tx, &key.agent_id).unwrap_or(true) {
        return Err(DispatchBlock::RecoveryHold);
    }
    if turn_fence(tx, &key.agent_id) != turn {
        return Err(DispatchBlock::FenceMoved);
    }
    match live_session(tx, &key.agent_id)? {
        Some(live) if live.key == *key => Ok(()),
        _ => Err(DispatchBlock::FenceMoved),
    }
}

/// True while any session of `agent_id`, on any route or account, is in `recovery_hold`: its turn may still run, so
/// no other runtime for the agent may reserve, spawn or take a turn until the Owner resumes it.
pub fn agent_has_recovery_hold(tx: &Tx, agent_id: &str) -> Result<bool, StoreError> {
    let durable = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .is_some_and(|meta| meta.hold.is_some());
    Ok(durable || agent_has_session_recovery_hold(tx, agent_id)?)
}

/// True while a session of `agent_id` is in `recovery_hold`, ignoring the agent's durable `AgentMeta.hold`.
pub fn agent_has_session_recovery_hold(tx: &Tx, agent_id: &str) -> Result<bool, StoreError> {
    let held: bool = tx.sql.query_row(
        "SELECT EXISTS(SELECT 1 FROM session_handles WHERE agent_id = ?1 AND state = ?2)",
        params![agent_id, HandleState::RecoveryHold.as_str()],
        |row| row.get(0),
    )?;
    Ok(held)
}

/// `warm → hibernating` after quiescence and the turn cross-fence; advances `process_gen`.
pub fn begin_hibernate(
    tx: &Tx,
    key: &SessionKey,
    expected: Fence,
    turn: TurnFence,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Warm)?;
    check_turn_fence(tx, &key.agent_id, turn)?;
    quiescence(tx, &key.agent_id).map_err(StoreError::Busy)?;
    dispatch_quiescence(tx, key).map_err(StoreError::Busy)?;
    let current = require_fence(tx, key, expected)?;
    cas(
        tx,
        key,
        expected,
        None,
        &[
            ("state", state(HandleState::Hibernating)),
            ("process_gen", Value::Integer(expected.process_gen + 1)),
            ("checkpoint_ref", current.checkpoint().floor().value()),
        ],
    )
}

/// Persists the durable checkpoint reference while still `hibernating`, before the process exits.
pub fn record_checkpoint(
    tx: &Tx,
    key: &SessionKey,
    expected: Fence,
    checkpoint_ref: &str,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Hibernating)?;
    let current = require_fence(tx, key, expected)?;
    cas(
        tx,
        key,
        expected,
        None,
        &[(
            "checkpoint_ref",
            current.checkpoint().with_native(checkpoint_ref).value(),
        )],
    )
}

/// `hibernating → hibernated` after exit; requires the recorded `checkpoint_ref` and an unmoved turn.
pub fn commit_hibernated(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    checkpoint_ref: &str,
    turn: TurnFence,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Hibernating)?;
    check_turn_fence(tx, &key.agent_id, turn)?;
    let current = require(tx.sql, key)?;
    if current.checkpoint().native.as_deref() != Some(checkpoint_ref) {
        return Err(StoreError::StaleFence {
            key: key.clone(),
            expected,
        });
    }
    let handle = cas(
        tx,
        key,
        expected,
        None,
        &[
            ("state", state(HandleState::Hibernated)),
            ("launch_marker_state", marker(LaunchMarker::Idle)),
        ],
    )?;
    forget_process(tx, key);
    Ok(handle)
}

/// `warm → hibernated` for a session whose runtime provably died with the daemon; `via_handoff` drops the native session for a transcript replay.
pub fn release_warm(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    via_handoff: bool,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Warm)?;
    let handle = require(tx.sql, key)?;
    let mut set = vec![
        ("state", state(HandleState::Hibernated)),
        ("launch_marker_state", marker(LaunchMarker::Idle)),
        ("process_gen", Value::Integer(expected.process_gen + 1)),
        ("resume_attempt_id", Value::Null),
        ("control_channel_uri", Value::Null),
        ("session_bind_token", Value::Null),
    ];
    if via_handoff {
        let packet_id = write_handoff_packet(tx, &handle, handle.session_gen)?;
        set.extend([
            (
                "checkpoint_ref",
                handle.checkpoint().with_handoff(&packet_id).value(),
            ),
            ("external_session_id", Value::Null),
        ]);
    } else {
        set.push(("checkpoint_ref", handle.checkpoint().floor().value()));
    }
    let released = cas(tx, key, expected, None, &set)?;
    forget_process(tx, key);
    Ok(released)
}

/// The boot marker a retire leaves on the source row; `checkpoint_ref` = `retire:<intent_key>`.
pub const RETIRE_CHECKPOINT_PREFIX: &str = "retire:";

/// A retire marker that carries a `fresh:` watermark is `retire:fresh=<n>;<intent>`; no restart intent key starts with `fresh=`.
const RETIRE_CARRIED_PREFIX: &str = "fresh=";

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
    fn floor(&self) -> Self {
        Self {
            fresh: self.fresh,
            ..Self::default()
        }
    }

    fn with_native(&self, native: &str) -> Self {
        Self {
            native: Some(native.to_owned()),
            ..self.floor()
        }
    }

    fn with_handoff(&self, packet_id: &str) -> Self {
        Self {
            handoff: Some(packet_id.to_owned()),
            ..self.floor()
        }
    }

    fn value(&self) -> Value {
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

/// The restart a `retire:`-marked row belongs to.
pub fn retiring_intent(handle: &SessionHandle) -> Option<String> {
    handle.checkpoint().retire
}

/// `warm → hibernating` for a restart's retire: CAS on the source gen and the restart's `origin` fence, no quiescence (the restart's own claim holds the session); stamps `Retiring`.
pub fn begin_retire(
    tx: &Tx,
    key: &SessionKey,
    expected: Fence,
    origin: TurnFence,
    claim: &OutboxClaim,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Warm)?;
    if let Some(fence) = resume_fence(tx, &key.agent_id) {
        return Err(StoreError::Blocked(fence.into()));
    }
    check_turn_fence(tx, &key.agent_id, origin)?;
    if claim.intent_key.starts_with(RETIRE_CARRIED_PREFIX) {
        return Err(StoreError::Corrupt(format!(
            "restart intent {:?} collides with the retire marker grammar",
            claim.intent_key
        )));
    }
    let current = require_fence(tx, key, expected)?;
    advance_phase(tx, claim, RestartPhase::Retiring, &["claimed"])?;
    let retire = CheckpointRef {
        retire: Some(claim.intent_key.clone()),
        ..current.checkpoint().floor()
    };
    cas(
        tx,
        key,
        expected,
        None,
        &[
            ("state", state(HandleState::Hibernating)),
            ("process_gen", Value::Integer(expected.process_gen + 1)),
            ("checkpoint_ref", retire.value()),
        ],
    )
}

/// `→ hibernated` with the native session, binding and process dropped and `Retired` stamped in the same tx, so only a retired source's descendant is fresh.
/// Accepts a `retire:`-marked `hibernating`/`recovery_hold` row after proven exit, a dead `warm` row at boot, or a cold `hibernated` row.
/// The worker's commit is fenced on the restart's `origin` turn and pin and the Stop/Pause/lease gate, like `begin_retire`.
pub fn commit_retired(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    origin: TurnFence,
    claim: &OutboxClaim,
) -> Result<SessionHandle, StoreError> {
    if let Some(fence) = resume_fence(tx, &key.agent_id) {
        return Err(StoreError::Blocked(fence.into()));
    }
    check_turn_fence(tx, &key.agent_id, origin)?;
    commit_retired_in(tx, key, expected, claim, &["claimed"])
}

/// `commit_retired` at boot, where the restart row may be `pending` or `claimed` at whatever generation it now has.
pub fn commit_retired_on_boot(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    intent_key: &str,
) -> Result<SessionHandle, StoreError> {
    let row = restart_row(tx, intent_key)?.ok_or(StoreError::Blocked(DispatchBlock::FenceMoved))?;
    let claim = OutboxClaim {
        intent_key: intent_key.to_owned(),
        claim_generation: row.claim_generation,
    };
    commit_retired_in(tx, key, expected, &claim, &["pending", "claimed"])
}

fn commit_retired_in(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    claim: &OutboxClaim,
    states: &[&str],
) -> Result<SessionHandle, StoreError> {
    let current = require_fence(tx, key, expected)?;
    let marked = retiring_intent(&current).as_deref() == Some(claim.intent_key.as_str());
    let process_gen = match expected.state {
        HandleState::Hibernating | HandleState::RecoveryHold if marked => expected.process_gen,
        HandleState::Warm => expected.process_gen + 1,
        HandleState::Hibernated => expected.process_gen,
        _ => {
            return Err(StoreError::StaleFence {
                key: key.clone(),
                expected,
            });
        }
    };
    advance_phase(tx, claim, RestartPhase::Retired, states)?;
    if let Some(native) = &current.external_session_id
        && let Some(account) = tx.internal().accounts.get_mut(&key.account_key)
    {
        account.codex_thread_totals.remove(native);
    }
    let retired = cas(
        tx,
        key,
        expected,
        None,
        &[
            ("state", state(HandleState::Hibernated)),
            ("launch_marker_state", marker(LaunchMarker::Idle)),
            ("process_gen", Value::Integer(process_gen)),
            ("external_session_id", Value::Null),
            ("resume_attempt_id", Value::Null),
            ("control_channel_uri", Value::Null),
            ("process_group_token", Value::Null),
            ("session_bind_token", Value::Null),
            ("checkpoint_ref", current.checkpoint().floor().value()),
        ],
    )?;
    stamp_envelope_in(
        tx,
        claim,
        ENVELOPE_RETIRED_SOURCE,
        &RetiredSource::of(&retired),
        states,
    )?;
    forget_process(tx, key);
    leave_hold(tx, key);
    Ok(retired)
}

/// A `retire:`-marked row whose restart is no longer current, after proven exit: `hibernated` keeping its native session for a later resume.
pub fn abandon_retire(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
) -> Result<SessionHandle, StoreError> {
    let current = require(tx.sql, key)?;
    let marked = matches!(
        expected.state,
        HandleState::Hibernating | HandleState::RecoveryHold
    ) && retiring_intent(&current).is_some();
    if !marked {
        return Err(StoreError::StaleFence {
            key: key.clone(),
            expected,
        });
    }
    let kept = cas(
        tx,
        key,
        expected,
        None,
        &[
            ("state", state(HandleState::Hibernated)),
            ("launch_marker_state", marker(LaunchMarker::Idle)),
            ("resume_attempt_id", Value::Null),
            ("control_channel_uri", Value::Null),
            ("session_bind_token", Value::Null),
            ("checkpoint_ref", current.checkpoint().floor().value()),
        ],
    )?;
    forget_process(tx, key);
    leave_hold(tx, key);
    Ok(kept)
}

/// `hibernating`/`resuming`/`warm → recovery_hold`; the process identity is kept until exit is proven, and a
/// `spawning` marker whose identity is still unknown stays (that launch may be running).
pub fn hold_for_recovery(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
) -> Result<SessionHandle, StoreError> {
    hold(tx, key, expected, true)
}

/// The hold; `launch_may_run` false when the caller proved the provider never ran, so the marker always resets.
fn hold(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    launch_may_run: bool,
) -> Result<SessionHandle, StoreError> {
    if !matches!(
        expected.state,
        HandleState::Hibernating | HandleState::Resuming | HandleState::Warm
    ) {
        return Err(StoreError::StaleFence {
            key: key.clone(),
            expected,
        });
    }
    let current = require_fence(tx, key, expected)?;
    let mut set = vec![("state", state(HandleState::RecoveryHold))];
    let unknown_launch =
        current.launch_marker == LaunchMarker::Spawning && session_process(tx, key).is_none();
    if !(launch_may_run && unknown_launch) {
        set.push(("launch_marker_state", marker(LaunchMarker::Idle)));
    }
    enter_hold(tx, key, expected, None, &set)
}

/// The `AgentMeta.session_holds` slot of `key`'s session.
pub fn hold_slot(key: &SessionKey) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}",
        key.harness_key, key.provider_key, key.account_key
    )
}

/// The agent's next hold id; every write that starts a hold instance, agent or session, takes one.
pub fn mint_hold_id(meta: &mut crate::state::AgentMeta) -> u64 {
    meta.hold_seq += 1;
    meta.hold_seq
}

/// The only way a row enters `recovery_hold`: the CAS plus a new hold id, so no earlier Owner request covers it.
fn enter_hold(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    marker: Option<LaunchMarker>,
    set: &[(&str, Value)],
) -> Result<SessionHandle, StoreError> {
    let held = cas(tx, key, expected, marker, set)?;
    if let Some(meta) = tx.internal().agents.get_mut(&key.agent_id) {
        let hold_id = mint_hold_id(meta);
        meta.session_holds.insert(hold_slot(key), hold_id);
    }
    Ok(held)
}

/// The hold id of `key`'s current `recovery_hold` instance, if one was minted.
pub fn session_hold_id(tx: &Tx, key: &SessionKey) -> Option<u64> {
    tx.internal_ref()
        .agents
        .get(&key.agent_id)?
        .session_holds
        .get(&hold_slot(key))
        .copied()
}

/// `key` left `recovery_hold`: its hold id and every Owner request naming it are consumed in this tx.
fn leave_hold(tx: &mut Tx, key: &SessionKey) {
    if let Some(meta) = tx.internal().agents.get_mut(&key.agent_id)
        && let Some(hold_id) = meta.session_holds.remove(&hold_slot(key))
    {
        meta.owner_recovery
            .retain(|request| request.hold_id != hold_id);
    }
}

/// `recovery_hold → hibernated` once the caller proved exit, settled claims and verified `checkpoint_ref`.
pub fn release_recovery(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    checkpoint_ref: &str,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::RecoveryHold)?;
    let held = require_fence(tx, key, expected)?;
    let handle = cas(
        tx,
        key,
        expected,
        None,
        &[
            ("state", state(HandleState::Hibernated)),
            ("launch_marker_state", marker(LaunchMarker::Idle)),
            (
                "checkpoint_ref",
                held.checkpoint().with_native(checkpoint_ref).value(),
            ),
            ("resume_attempt_id", Value::Null),
            ("control_channel_uri", Value::Null),
            ("session_bind_token", Value::Null),
        ],
    )?;
    forget_process(tx, key);
    leave_hold(tx, key);
    Ok(handle)
}

pub const HANDOFF_CHECKPOINT_PREFIX: &str = "handoff:";

/// `recovery_hold → hibernated` with no usable checkpoint: records a transcript `handoff_packets` row and drops the native session.
pub fn release_with_handoff(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::RecoveryHold)?;
    let handle = require(tx.sql, key)?;
    let packet_id = write_handoff_packet(tx, &handle, handle.session_gen)?;
    let released = cas(
        tx,
        key,
        expected,
        None,
        &[
            ("state", state(HandleState::Hibernated)),
            ("launch_marker_state", marker(LaunchMarker::Idle)),
            (
                "checkpoint_ref",
                handle.checkpoint().with_handoff(&packet_id).value(),
            ),
            ("external_session_id", Value::Null),
            ("resume_attempt_id", Value::Null),
            ("control_channel_uri", Value::Null),
            ("session_bind_token", Value::Null),
        ],
    )?;
    forget_process(tx, key);
    leave_hold(tx, key);
    Ok(released)
}

/// Records the transcript packet replacing native session `from_gen` with an empty one: every committed ordinal past a pending `fresh:` discard.
/// It is session-scoped, so unlike a route packet no pin generation bounds it.
fn write_handoff_packet(
    tx: &Tx,
    handle: &SessionHandle,
    from_gen: i64,
) -> Result<String, StoreError> {
    let key = &handle.key;
    let thread_id = agent_thread(tx, &key.agent_id)?;
    let covered_to = ordinal(tx.transcripts().max_ordinal(&thread_id)?);
    let packet_id = format!("{}{from_gen}", handoff::packet_prefix(key));
    tx.sql.execute(
        "INSERT OR IGNORE INTO handoff_packets (packet_id, thread_id, from_generation, to_generation, covered_from, covered_to, artifact_ref)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            packet_id,
            thread_id,
            from_gen,
            from_gen + 1,
            handle.checkpoint().fresh.map_or(1, |watermark| watermark + 1),
            covered_to,
            format!("{TRANSCRIPT_ARTIFACT_PREFIX}{thread_id}"),
        ],
    )?;
    Ok(packet_id)
}

/// `resuming`/`spawning` whose adapter refused a native resume (nothing started): rechecks admission and `launch_fence(turn)`, then records the handoff packet and drops the native id so the same attempt spawns fresh.
pub fn resume_via_handoff(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    turn: TurnFence,
    admission_open: bool,
) -> Result<Spawn, StoreError> {
    check_state(key, expected, HandleState::Resuming)?;
    let fenced = match admission_open {
        false => Err(DispatchBlock::ShuttingDown),
        true => launch_fence(tx, key, turn),
    };
    if let Err(block) = fenced {
        return Ok(Spawn::Cancelled(
            revert_unstarted(tx, key, expected)?,
            block,
        ));
    }
    let handle = require(tx.sql, key)?;
    let packet_id = write_handoff_packet(tx, &handle, expected.session_gen - 1)?;
    cas(
        tx,
        key,
        expected,
        Some(LaunchMarker::Spawning),
        &[
            (
                "checkpoint_ref",
                handle.checkpoint().with_handoff(&packet_id).value(),
            ),
            ("external_session_id", Value::Null),
        ],
    )
    .map(Spawn::Authorized)
}

/// What one delivery carries: the replay a replacement session still needs, and the ordinal the delivery covers through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedDelivery {
    pub replay: Option<HandoffReplay>,
    /// Pass to `commit_turn_accepted` once the runtime accepts; never recomputed from the transcript later.
    pub delivered_through: i64,
    pub is_migration_continuation: bool,
}

/// Transcript `key`'s session must replay before `attempt`'s input, without the delivery cursor.
pub fn pending_replay(
    tx: &Tx,
    key: &SessionKey,
    attempt: &TurnAttempt,
) -> Result<Option<HandoffReplay>, StoreError> {
    Ok(prepare_delivery(tx, key, attempt)?.replay)
}

/// Prepares `attempt`'s delivery: the replay is pending while a handoff packet covers ordinals past `last_delivered_ordinal`, cut before the attempt's input.
pub fn prepare_delivery(
    tx: &Tx,
    key: &SessionKey,
    attempt: &TurnAttempt,
) -> Result<PreparedDelivery, StoreError> {
    let handle = require(tx.sql, key)?;
    let thread_id = agent_thread(tx, &key.agent_id)?;
    let newest = ordinal(tx.transcripts().max_ordinal(&thread_id)?);
    let input = tx
        .transcripts()
        .turn_ordinals(&thread_id, &attempt.turn_id)?;
    let delivered_through = input.map_or(newest, |(_, last)| ordinal(last));
    let current_input = input.map(|(first, _)| ordinal(first));
    let replay = replay_before(tx, &handle, &thread_id, current_input, newest)?;
    let (replay, is_migration_continuation) = match replay {
        Some(existing) => (Some(existing), false),
        None if handle.last_delivered_ordinal == 0 => {
            match migrated_continuation_replay(tx, &handle, &thread_id, current_input, newest)? {
                Some(migrated) => (Some(migrated), true),
                None => (None, false),
            }
        }
        None => (None, false),
    };
    Ok(PreparedDelivery {
        replay,
        delivered_through,
        is_migration_continuation,
    })
}

#[derive(Clone, Copy)]
struct ReplayBudget {
    bytes: usize,
    tokens: usize,
}

impl ReplayBudget {
    fn can_spend(self, bytes: usize, tokens: usize) -> bool {
        bytes <= self.bytes && tokens <= self.tokens
    }

    fn spend(&mut self, bytes: usize, tokens: usize) -> bool {
        if !self.can_spend(bytes, tokens) {
            return false;
        }
        self.bytes -= bytes;
        self.tokens -= tokens;
        true
    }
}

fn clip_inline(text: &str, max_bytes: usize) -> String {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.len() <= max_bytes {
        return clean;
    }
    let ellipsis = '…'.len_utf8();
    let mut end = max_bytes.saturating_sub(ellipsis).min(clean.len());
    while end > 0 && !clean.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = clean[..end].to_owned();
    out.push('…');
    out
}

fn fit_text_to_budget(text: &str, max_bytes: usize, max_tokens: usize) -> String {
    use crate::mcp::preamble::estimate_tokens;
    let trimmed = text.trim();
    if trimmed.len() <= max_bytes && estimate_tokens(trimmed) <= max_tokens {
        return trimmed.to_owned();
    }
    let ellipsis = "…";
    let ellipsis_bytes = ellipsis.len();
    let ellipsis_tokens = estimate_tokens(ellipsis);
    if max_bytes <= ellipsis_bytes || max_tokens <= ellipsis_tokens {
        return String::new();
    }
    let mut end = trimmed.len().min(max_bytes - ellipsis_bytes);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    while end > 0 && estimate_tokens(&trimmed[..end]) + ellipsis_tokens > max_tokens {
        let excess = (estimate_tokens(&trimmed[..end]) + ellipsis_tokens) - max_tokens;
        end = end.saturating_sub(excess.max(1));
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
    }
    if end == 0 {
        return String::new();
    }
    let mut out = trimmed[..end].to_owned();
    out.push('…');
    out
}

fn rendered_message_cost(ordinal: i64, role: ReplayRole, text: &str) -> (usize, usize) {
    use crate::mcp::preamble::estimate_tokens;
    let rendered = format!("<message ordinal=\"{ordinal}\" role=\"{role}\">\n{text}\n</message>\n");
    (rendered.len(), estimate_tokens(&rendered))
}

fn rendered_message_overhead(ordinal: i64, role: ReplayRole) -> (usize, usize) {
    rendered_message_cost(ordinal, role, "")
}

fn migrated_continuation_replay(
    tx: &Tx,
    handle: &SessionHandle,
    thread_id: &str,
    current_input: Option<i64>,
    newest: i64,
) -> Result<Option<HandoffReplay>, StoreError> {
    use crate::mcp::preamble::estimate_tokens;
    let Some(mig) = read_migrated_thread_meta(tx.sql, &handle.key.agent_id) else {
        return Ok(None);
    };
    if mig.imported_through_ordinal == 0 {
        return Ok(None);
    }
    let covered_from = effective_fresh_watermark(tx, handle).map_or(1, |watermark| watermark + 1);
    let input_ceiling = current_input.map_or(newest, |input| input.saturating_sub(1));
    let covered_to = ordinal(mig.imported_through_ordinal).min(input_ceiling);
    if covered_to < covered_from || covered_to <= 0 {
        return Ok(None);
    }
    let all_messages = replay_messages(
        tx,
        &handle.key.agent_id,
        thread_id,
        covered_from,
        covered_to,
    )?;
    if all_messages.is_empty() {
        return Ok(None);
    }

    let packet_id = format!("migration:{}", handle.key.agent_id);
    let mut header = format!(
        "Migrated from {} (thread {})",
        clip_inline(&mig.source_flavor, 64),
        clip_inline(&mig.source_thread_id, 96),
    );
    if let Some(native) = mig
        .native_session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        header.push_str(&format!(", native session {}", clip_inline(native, 96)));
    }
    header.push_str(&format!(
        ". Prior transcript #{covered_from}..=#{covered_to} ({} messages).",
        all_messages.len()
    ));

    let envelope = format!(
        "<akort-handoff packet=\"{packet_id}\" covered=\"{covered_from}..={covered_to}\">\n\
         This is a replacement session. The previous session's transcript was not resumed natively; it is replayed below.\n\
         <summary>\n{header}\n</summary>\n\
         </akort-handoff>"
    );
    let mut remaining = ReplayBudget {
        bytes: MIGRATION_REPLAY_MAX_BYTES.saturating_sub(envelope.len()),
        tokens: MIGRATION_REPLAY_MAX_TOKENS.saturating_sub(estimate_tokens(&envelope)),
    };

    let mut total_msg_bytes = 0usize;
    let mut total_msg_tokens = 0usize;
    for msg in &all_messages {
        let (b, t) = rendered_message_cost(msg.ordinal, msg.role, &msg.text);
        total_msg_bytes = total_msg_bytes.saturating_add(b);
        total_msg_tokens = total_msg_tokens.saturating_add(t);
    }
    if remaining.can_spend(total_msg_bytes, total_msg_tokens) {
        return Ok(Some(HandoffReplay {
            packet_id,
            covered_from,
            covered_to,
            summary: Some(header),
            messages: all_messages,
        }));
    }

    let mut tail_budget = ReplayBudget {
        bytes: (remaining.bytes * 65) / 100,
        tokens: (remaining.tokens * 65) / 100,
    };
    let mut tail_reversed = Vec::new();
    let mut tail_start = all_messages.len();
    for (idx, msg) in all_messages.iter().enumerate().rev() {
        let (ov_bytes, ov_tokens) = rendered_message_overhead(msg.ordinal, msg.role);
        let avail_bytes = tail_budget.bytes.saturating_sub(ov_bytes);
        let avail_tokens = tail_budget.tokens.saturating_sub(ov_tokens);
        if avail_bytes < MIGRATION_MIN_MSG_BYTES || avail_tokens < MIGRATION_MIN_MSG_TOKENS {
            if !tail_reversed.is_empty() {
                break;
            }
            if avail_bytes == 0 || avail_tokens == 0 {
                break;
            }
        }
        let max_bytes = avail_bytes.min(MIGRATION_TAIL_MSG_MAX_BYTES);
        let fitted = fit_text_to_budget(&msg.text, max_bytes, avail_tokens);
        if fitted.is_empty() {
            break;
        }
        let (cost_bytes, cost_tokens) = rendered_message_cost(msg.ordinal, msg.role, &fitted);
        if !tail_budget.spend(cost_bytes, cost_tokens) || !remaining.spend(cost_bytes, cost_tokens)
        {
            break;
        }
        tail_reversed.push(ReplayMessage {
            ordinal: msg.ordinal,
            role: msg.role,
            text: fitted,
        });
        tail_start = idx;
    }
    tail_reversed.reverse();

    let mut summary = header;
    if tail_start > 0 {
        let mut earlier: Vec<(u8, &ReplayMessage)> = all_messages[..tail_start]
            .iter()
            .map(|msg| {
                let weight = match msg.role {
                    ReplayRole::Owner | ReplayRole::Coordinator | ReplayRole::System => 0,
                    ReplayRole::Agent if !msg.text.starts_with("[tool ") => 1,
                    ReplayRole::Agent => 2,
                };
                (weight, msg)
            })
            .collect();
        earlier.sort_by(|a, b| (a.0, b.1.ordinal).cmp(&(b.0, a.1.ordinal)));
        let mut chosen: Vec<(i64, String)> = Vec::new();
        for (_, msg) in earlier {
            if remaining.bytes < MIGRATION_MIN_MSG_BYTES
                || remaining.tokens < MIGRATION_MIN_MSG_TOKENS
            {
                break;
            }
            let line = format!(
                "\n[#{} {}] {}",
                msg.ordinal,
                msg.role,
                clip_inline(&msg.text, MIGRATION_SUMMARY_EXCERPT_BYTES)
            );
            let cost_bytes = line.len();
            let cost_tokens = estimate_tokens(&line);
            if remaining.spend(cost_bytes, cost_tokens) {
                chosen.push((msg.ordinal, line));
            }
        }
        chosen.sort_by_key(|(ord, _)| *ord);
        for (_, line) in chosen {
            summary.push_str(&line);
        }
    }

    Ok(Some(HandoffReplay {
        packet_id,
        covered_from,
        covered_to,
        summary: Some(summary),
        messages: tail_reversed,
    }))
}

/// How a `handoff_packets` row relates to one session key, from its id past the key's prefix.
enum PacketScope {
    /// `pin<generation>`: a route switch's packet, valid only up to the current pin generation.
    Route,
    /// `<session_gen>`: a hibernation fallback of that session; no pin bounds it, and its `to_generation` predates the pin.
    Session,
}

fn packet_scope(packet_id: &str, prefix: &str) -> Option<PacketScope> {
    let owned = packet_id.strip_prefix(prefix)?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    match owned.strip_prefix("pin") {
        Some(generation) if digits(generation) => Some(PacketScope::Route),
        Some(_) => None,
        None => digits(owned).then_some(PacketScope::Session),
    }
}

/// The best packet so far: its `(rank, covered_to, packet_id)` order and what it delivers over its `(covered_from, covered_to)`.
type Selected = ((i64, i64, String), (PacketPayload, i64, i64));

/// What a selected packet delivers: the thread's transcript, or the Compact text of its pin generation.
enum PacketPayload {
    Transcript,
    Compact(String),
}

fn packet_payload(
    tx: &Tx,
    agent_id: &str,
    packet_id: &str,
    artifact_ref: &str,
    to_generation: i64,
) -> Result<Option<PacketPayload>, StoreError> {
    if artifact_ref.starts_with(TRANSCRIPT_ARTIFACT_PREFIX) {
        return Ok(Some(PacketPayload::Transcript));
    }
    let compact = u64::try_from(to_generation)
        .ok()
        .filter(|generation| artifact_ref == handoff::artifact_id(agent_id, *generation));
    if let Some(generation) = compact {
        return handoff::compact_seed(tx, agent_id, generation)
            .map(|text| Some(PacketPayload::Compact(text)))
            .ok_or_else(|| {
                StoreError::Corrupt(format!(
                    "handoff packet {packet_id}: artifact {artifact_ref:?} has no text"
                ))
            });
    }
    match artifact_ref.starts_with(handoff::ARTIFACT_PREFIX) {
        true => Ok(None),
        false => Err(StoreError::Corrupt(format!(
            "handoff packet {packet_id}: summary artifact {artifact_ref:?} is not resolvable"
        ))),
    }
}

/// The Compact text reduced to the transcript excerpts inside `[covered_from, covered_to]`; the stored artifact is untouched.
fn clip_compact_text(text: &str, covered_from: i64, covered_to: i64) -> String {
    let excerpt_ordinal = |line: &str| -> Option<i64> {
        let rest = line.strip_prefix("[#")?;
        rest[..rest.find(|c: char| !c.is_ascii_digit())?]
            .parse()
            .ok()
    };
    let mut lines = text.lines();
    let mut clipped = lines.next().unwrap_or_default().to_owned();
    clipped.push_str(&format!(" Delivered here: #{covered_from}..#{covered_to}."));
    for line in lines {
        if excerpt_ordinal(line).is_none_or(|at| (covered_from..=covered_to).contains(&at)) {
            clipped.push('\n');
            clipped.push_str(line);
        }
    }
    clipped
}

pub fn effective_replay_floor(
    sql: &Connection,
    agent_id: &str,
    internal_watermark: Option<u64>,
) -> u64 {
    let checkpoint_floor = list_for_agent(sql, agent_id)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|handle| handle.checkpoint().fresh)
        .filter(|&watermark| watermark > 0)
        .map(|watermark| watermark as u64)
        .max()
        .unwrap_or(0);
    checkpoint_floor.max(internal_watermark.unwrap_or(0))
}

fn effective_fresh_watermark(tx: &Tx, handle: &SessionHandle) -> Option<i64> {
    let internal_wm = tx
        .internal_ref()
        .agents
        .get(&handle.key.agent_id)
        .and_then(|meta| meta.fresh_context_watermark);
    let floor = effective_replay_floor(tx.sql, &handle.key.agent_id, internal_wm);
    let floor = (floor > 0).then(|| ordinal(floor));
    match (handle.checkpoint().fresh, floor) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// True when `handle` still holds native or warm state from before the agent's effective fresh-context floor.
pub fn handle_has_stale_pre_clear_context(tx: &Tx, handle: &SessionHandle) -> bool {
    if handle.state == HandleState::Closed {
        return false;
    }
    let has_native_or_warm =
        handle.external_session_id.is_some() || handle.state == HandleState::Warm;
    if !has_native_or_warm {
        return false;
    }
    if handle.checkpoint().fresh.is_some() {
        return true;
    }
    let Some(floor) = effective_fresh_watermark(tx, handle) else {
        return false;
    };
    floor > 0 && handle.last_delivered_ordinal < floor
}

pub fn clear_pending_fresh_for_attempt(
    tx: &mut Tx,
    agent_id: &str,
    intent_key: &str,
    turn_generation: u64,
    delivered_through: i64,
) {
    let Some(meta) = tx.internal().agents.get_mut(agent_id) else {
        return;
    };
    if !meta.pending_fresh_context {
        return;
    }
    let owns_attempt = meta.active_attempt.as_ref().is_some_and(|active| {
        active.intent_key == intent_key && active.turn_generation == turn_generation
    });
    let floor = meta.fresh_context_watermark.map(ordinal).unwrap_or(0);
    if owns_attempt && delivered_through >= floor {
        meta.pending_fresh_context = false;
    }
}

fn replay_before(
    tx: &Tx,
    handle: &SessionHandle,
    thread_id: &str,
    current_input: Option<i64>,
    newest: i64,
) -> Result<Option<HandoffReplay>, StoreError> {
    let key = &handle.key;
    let floor = handle
        .last_delivered_ordinal
        .max(effective_fresh_watermark(tx, handle).unwrap_or(0));
    let prefix = handoff::packet_prefix(key);
    let pin_generation = tx
        .get::<v1::Pin>(&key.agent_id)
        .map(|pin| ordinal(pin.generation));
    let mut candidates = tx.sql.prepare(
        "SELECT packet_id, artifact_ref, to_generation, covered_from, covered_to FROM handoff_packets
         WHERE thread_id = ?1 AND substr(packet_id, 1, length(?2)) = ?2 AND covered_to > ?3",
    )?;
    let rows = candidates.query_map(params![thread_id, prefix, floor], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })?;
    let mut best: Option<Selected> = None;
    for row in rows {
        let (packet_id, artifact_ref, to_generation, packet_from, packet_to) = row?;
        let rank = match (packet_scope(&packet_id, &prefix), pin_generation) {
            (Some(PacketScope::Route), Some(pin)) if to_generation <= pin => to_generation,
            (Some(PacketScope::Session), pin) => to_generation.min(pin.unwrap_or(i64::MAX)),
            _ => continue,
        };
        let order = (rank, packet_to, packet_id);
        if best.as_ref().is_some_and(|(held, _)| order <= *held) {
            continue;
        }
        let Some(payload) =
            packet_payload(tx, &key.agent_id, &order.2, &artifact_ref, to_generation)?
        else {
            continue;
        };
        best = Some((order, (payload, packet_from, packet_to)));
    }
    let Some(((_, _, packet_id), (payload, packet_from, packet_to))) = best else {
        return Ok(None);
    };
    let covered_from = packet_from.max(floor + 1);
    let covered_to = packet_to.min(current_input.map_or(newest, |input| input - 1));
    if covered_to < covered_from {
        return Ok(None);
    }
    let (summary, messages) = match payload {
        PacketPayload::Compact(text) => (
            Some(clip_compact_text(&text, covered_from, covered_to)),
            Vec::new(),
        ),
        PacketPayload::Transcript => (
            None,
            replay_messages(tx, &key.agent_id, thread_id, covered_from, covered_to)?,
        ),
    };
    Ok(Some(HandoffReplay {
        packet_id,
        covered_from,
        covered_to,
        summary,
        messages,
    }))
}

/// The thread's replayable messages in `[covered_from, covered_to]`, in ordinal order, without undelivered wakes.
fn replay_messages(
    tx: &Tx,
    agent_id: &str,
    thread_id: &str,
    covered_from: i64,
    covered_to: i64,
) -> Result<Vec<ReplayMessage>, StoreError> {
    let mut covered = tx
        .transcripts()
        .thread_range(thread_id, saturated_range(covered_from, covered_to))?;
    covered.retain(|item| !crate::mission::waves::is_undelivered_wake(item));
    let mut messages = Vec::with_capacity(covered.len());
    for item in &covered {
        if let Some(message) = replay_message(tx, agent_id, thread_id, item)? {
            messages.push(message);
        }
    }
    Ok(messages)
}

/// `key`'s agent transcript in `[covered_from, covered_to]` as replay messages (Owner Keep restart).
pub fn transcript_replay(
    tx: &Tx,
    key: &SessionKey,
    covered_from: i64,
    covered_to: i64,
) -> Result<Vec<ReplayMessage>, StoreError> {
    let thread_id = agent_thread(tx, &key.agent_id)?;
    replay_messages(tx, &key.agent_id, &thread_id, covered_from, covered_to)
}

fn ordinal(raw: u64) -> i64 {
    i64::try_from(raw).unwrap_or(i64::MAX)
}

fn agent_thread(tx: &Tx, agent_id: &str) -> Result<String, StoreError> {
    tx.get::<v1::Agent>(agent_id)
        .map(|agent| agent.thread_id.clone())
        .filter(|thread_id| !thread_id.is_empty())
        .ok_or_else(|| StoreError::Corrupt(format!("agent {agent_id} has no thread")))
}

/// Text and tool summaries replay; markers, notices and evidence refs carry no conversational content.
fn replay_message(
    tx: &Tx,
    agent_id: &str,
    thread_id: &str,
    item: &v1::TranscriptItem,
) -> Result<Option<ReplayMessage>, StoreError> {
    use v1::transcript_item::Body;
    let (role, text) = match &item.body {
        Some(Body::Text(segment)) => {
            let role = match segment
                .author_role
                .and_then(|raw| v1::TranscriptSpeakerRole::try_from(raw).ok())
            {
                Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner) => ReplayRole::Owner,
                Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator) => {
                    ReplayRole::Coordinator
                }
                Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem) => ReplayRole::System,
                Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent) | None => ReplayRole::Agent,
            };
            let text = match &segment.continuation_ref {
                Some(full) if !crate::mission::waves::is_system_notice(segment) => {
                    full_text(tx, agent_id, thread_id, full, item.ordinal)?
                }
                _ => segment.text.clone(),
            };
            let text = if role == ReplayRole::Owner && !item.citations.is_empty() {
                let block = akort_proto::format_citations_block(&item.citations);
                if text.trim().is_empty() {
                    block
                } else {
                    format!("{block}\n\n{text}")
                }
            } else {
                text
            };
            (role, text)
        }
        Some(Body::Tool(tool)) => (
            ReplayRole::Agent,
            format!("[tool {}] {}", tool.tool_key, tool.summary),
        ),
        _ => return Ok(None),
    };
    Ok(Some(ReplayMessage {
        ordinal: ordinal(item.ordinal),
        role,
        text,
    }))
}

/// The sealed full body of a transcript text truncated to an inline excerpt.
fn full_text(
    tx: &Tx,
    agent_id: &str,
    thread_id: &str,
    reference: &v1::Ref,
    at: u64,
) -> Result<String, StoreError> {
    let consumer = v1::Target {
        environment_id: tx.env.to_owned(),
        mission_id: crate::mission::mission_of_agent(tx.state(), agent_id),
        thread_id: Some(thread_id.to_owned()),
        entity_id: Some(agent_id.to_owned()),
        ..Default::default()
    };
    let bytes = crate::staging::read_sealed_as_host(
        tx,
        reference,
        v1::StagePurpose::MessageBody,
        &consumer,
    )
    .map_err(|rejection| StoreError::Corrupt(format!("transcript ordinal {at}: {rejection:?}")))?;
    String::from_utf8(bytes)
        .map_err(|_| StoreError::Corrupt(format!("transcript ordinal {at}: body is not UTF-8")))
}

/// After the provider accepted a delivery on `key`'s session `session_gen`: advances `last_delivered_ordinal` to the prepared `delivered_through`, retiring any replay.
pub fn commit_turn_accepted(
    tx: &Tx,
    key: &SessionKey,
    session_gen: i64,
    delivered_through: i64,
) -> Result<SessionHandle, StoreError> {
    let handle = require(tx.sql, key)?;
    if handle.state != HandleState::Warm || handle.session_gen != session_gen {
        return Err(StoreError::StaleFence {
            key: key.clone(),
            expected: Fence {
                state: HandleState::Warm,
                session_gen,
                ..handle.fence()
            },
        });
    }
    cas(
        tx,
        key,
        handle.fence(),
        None,
        &[(
            "last_delivered_ordinal",
            Value::Integer(delivered_through.max(handle.last_delivered_ordinal)),
        )],
    )
}

/// First-launch reservation of the live pin's `key` under `binding` (from `SessionBinding::fresh`): `resuming`/`pre_spawn`, no native session yet.
pub fn reserve_fresh(
    tx: &Tx,
    key: &SessionKey,
    binding: &SessionBinding,
    turn: TurnFence,
) -> Result<SessionHandle, StoreError> {
    if let Some(fence) = resume_fence(tx, &key.agent_id) {
        return Err(StoreError::Blocked(fence.into()));
    }
    if agent_has_recovery_hold(tx, &key.agent_id)? {
        return Err(StoreError::Blocked(DispatchBlock::RecoveryHold));
    }
    if turn_fence(tx, &key.agent_id) != turn {
        return Err(StoreError::Blocked(DispatchBlock::FenceMoved));
    }
    let pinned = tx.get::<v1::Pin>(&key.agent_id).is_some_and(|pin| {
        pin.account_key == key.account_key
            && pin
                .route
                .as_ref()
                .is_some_and(|route| route.harness_key == key.harness_key)
    });
    if !pinned {
        return Err(StoreError::Blocked(DispatchBlock::FenceMoved));
    }
    if let Some(open) = live_session(tx, &key.agent_id).map_err(StoreError::Blocked)? {
        return Err(StoreError::Exists(open.key));
    }
    if !binding.resume_attempt_id.starts_with(FRESH_ATTEMPT_PREFIX) {
        return Err(StoreError::Corrupt(format!(
            "fresh launch attempt {:?} lacks the {FRESH_ATTEMPT_PREFIX} prefix",
            binding.resume_attempt_id
        )));
    }
    let previous = load(tx.sql, key)?;
    put_handle(
        tx,
        &SessionHandle {
            key: key.clone(),
            external_session_id: None,
            state: HandleState::Resuming,
            process_gen: previous.as_ref().map_or(1, |row| row.process_gen + 1),
            session_gen: binding.session_gen,
            resume_attempt_id: Some(binding.resume_attempt_id.clone()),
            launch_marker: LaunchMarker::PreSpawn,
            control_channel_uri: binding.control_channel_uri.clone(),
            process_group_token: None,
            session_bind_token: Some(binding.session_bind_token.clone()),
            last_delivered_ordinal: 0,
            last_activity_ms: previous.as_ref().map_or(0, |row| row.last_activity_ms),
            checkpoint_ref: previous
                .as_ref()
                .and_then(|row| row.checkpoint().floor().encode()),
        },
    )?;
    require(tx.sql, key)
}

/// Atomic `hibernated → resuming` reservation (`session_gen + 1`, `pre_spawn`, a fresh bind token), gated by `launch_fence` on the current turn.
pub fn reserve_resume(
    tx: &Tx,
    key: &SessionKey,
    expected: Fence,
    retry: bool,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Hibernated)?;
    launch_fence(tx, key, turn_fence(tx, &key.agent_id)).map_err(StoreError::Blocked)?;
    reserve(tx, key, expected, Some(LaunchMarker::Idle), retry)
}

/// `reserve_resume` for a restart's relaunch of its retired source: fenced on the restart's `origin` turn and pin, and on `claim` still `claimed` at its generation with `Retired` stamped.
/// Only the exact row `commit_retired` recorded relaunches (an unstarted cancel restores it); any other (e.g. a target a crash left behind and boot hibernated natively) is durably moved to `recovery_hold` in this tx.
pub fn reserve_relaunch(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    origin: TurnFence,
    claim: &OutboxClaim,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Hibernated)?;
    launch_fence(tx, key, origin).map_err(StoreError::Blocked)?;
    let Some(row) = restart_row(tx, &claim.intent_key)?.filter(|row| {
        row.state == "claimed"
            && row.claim_generation == claim.claim_generation
            && (row.envelopes.origin.is_none() || row.matches_origin(origin))
            && row.progress().phase == RestartPhase::Retired
    }) else {
        return Err(StoreError::Blocked(DispatchBlock::FenceMoved));
    };
    let current = require_fence(tx, key, expected)?;
    if !row.retired_source.is_some_and(|source| source.is(&current)) {
        enter_hold(
            tx,
            key,
            expected,
            None,
            &[
                ("state", state(HandleState::RecoveryHold)),
                ("launch_marker_state", marker(LaunchMarker::Idle)),
            ],
        )?;
        return Err(StoreError::Blocked(DispatchBlock::RecoveryHold));
    }
    reserve(tx, key, expected, Some(LaunchMarker::Idle), false)
}

/// `hibernating → resuming` when a turn started before the hibernated commit: the turn (`turn`, now live) wins.
pub fn resume_after_turn(
    tx: &Tx,
    key: &SessionKey,
    expected: Fence,
    turn: TurnFence,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Hibernating)?;
    launch_fence(tx, key, turn).map_err(StoreError::Blocked)?;
    reserve(tx, key, expected, None, false)
}

fn reserve(
    tx: &Tx,
    key: &SessionKey,
    expected: Fence,
    from_marker: Option<LaunchMarker>,
    retry: bool,
) -> Result<SessionHandle, StoreError> {
    let prefix = if retry { RETRY_ATTEMPT_PREFIX } else { "" };
    let attempt = format!("{prefix}{}", uuid::Uuid::now_v7());
    cas(
        tx,
        key,
        expected,
        from_marker,
        &[
            ("state", state(HandleState::Resuming)),
            ("session_gen", Value::Integer(expected.session_gen + 1)),
            ("resume_attempt_id", Value::Text(attempt)),
            ("launch_marker_state", marker(LaunchMarker::PreSpawn)),
            ("control_channel_uri", Value::Null),
            ("session_bind_token", Value::Text(new_bind_token())),
        ],
    )
}

/// The decision of the transaction that authorizes a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Spawn {
    /// `spawning` committed: the adapter may launch.
    Authorized(SessionHandle),
    /// A fence moved since the reservation; the unstarted reservation went back to `hibernated`.
    Cancelled(SessionHandle, DispatchBlock),
}

/// `pre_spawn → spawning` with the prepared host URI, immediately before the OS spawn or RPC, only while `launch_fence(turn)` holds.
pub fn mark_spawning(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    turn: TurnFence,
    control_channel_uri: Option<&str>,
) -> Result<Spawn, StoreError> {
    check_state(key, expected, HandleState::Resuming)?;
    if let Err(block) = launch_fence(tx, key, turn) {
        return Ok(Spawn::Cancelled(
            cancel_reservation(tx, key, expected)?,
            block,
        ));
    }
    let current = require_fence(tx, key, expected)?;
    let mut set = vec![
        ("launch_marker_state", marker(LaunchMarker::Spawning)),
        ("control_channel_uri", text(control_channel_uri)),
    ];
    if handle_has_stale_pre_clear_context(tx, &current) {
        if let Some(native) = &current.external_session_id
            && let Some(account) = tx.internal().accounts.get_mut(&key.account_key)
        {
            account.codex_thread_totals.remove(native);
        }
        let fresh_floor = CheckpointRef {
            fresh: effective_fresh_watermark(tx, &current),
            ..Default::default()
        };
        set.push(("external_session_id", Value::Null));
        set.push(("checkpoint_ref", fresh_floor.value()));
    }
    cas(tx, key, expected, Some(LaunchMarker::PreSpawn), &set).map(Spawn::Authorized)
}

/// `resuming`/`pre_spawn → hibernated`/`idle` (`closed` for a first launch); a relaunch of a retired source restores that exact row.
pub fn cancel_reservation(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Resuming)?;
    let current = require_fence(tx, key, expected)?;
    if let Some(source) = reserved_retired_source(tx, &current)? {
        return unreserve_relaunch(tx, &current, &source);
    }
    let reverted = cas(
        tx,
        key,
        expected,
        Some(LaunchMarker::PreSpawn),
        &[
            ("state", state(current.unstarted_state())),
            ("launch_marker_state", marker(LaunchMarker::Idle)),
            ("resume_attempt_id", Value::Null),
        ],
    )?;
    forget_process(tx, key);
    Ok(reverted)
}

/// A relaunch reservation consumes no generation: proven unstarted, it becomes `source` again (its gen, no bind token or attempt), so a retry reserves the same target gen; else it holds.
fn unreserve_relaunch(
    tx: &mut Tx,
    reserved: &SessionHandle,
    source: &RetiredSource,
) -> Result<SessionHandle, StoreError> {
    let (key, expected) = (&reserved.key, reserved.fence());
    if !proven_unstarted(tx, reserved) {
        return hold_for_recovery(tx, key, expected);
    }
    let restored = cas(
        tx,
        key,
        expected,
        Some(LaunchMarker::PreSpawn),
        &[
            ("state", state(HandleState::Hibernated)),
            ("launch_marker_state", marker(LaunchMarker::Idle)),
            ("session_gen", Value::Integer(source.session_gen)),
            ("resume_attempt_id", Value::Null),
            ("control_channel_uri", Value::Null),
            ("session_bind_token", Value::Null),
        ],
    )?;
    if !source.is(&restored) {
        return Err(StoreError::Corrupt(format!(
            "{key:?}: unreserved relaunch is not its retired source"
        )));
    }
    Ok(restored)
}

/// `resuming`/`spawning → recovery_hold`, keeping `spawning` and the attempt id: a launch whose identity is still unknown.
pub fn hold_unconfirmed_launch(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Resuming)?;
    enter_hold(
        tx,
        key,
        expected,
        Some(LaunchMarker::Spawning),
        &[("state", state(HandleState::RecoveryHold))],
    )
}

/// Records a late launch's identity on the hold that fenced its attempt; `false` when the row moved on.
pub fn record_held_launch(
    tx: &mut Tx,
    key: &SessionKey,
    session_gen: i64,
    attempt: &str,
    launch: &SessionLaunch,
) -> Result<bool, StoreError> {
    let Some(held) = load(tx.sql, key)? else {
        return Ok(false);
    };
    if held.state != HandleState::RecoveryHold
        || held.session_gen != session_gen
        || held.resume_attempt_id.as_deref() != Some(attempt)
    {
        return Ok(false);
    }
    cas(
        tx,
        key,
        held.fence(),
        None,
        &launch_columns_for(tx, &held, launch),
    )?;
    record_process(tx, key, launch, session_gen);
    Ok(true)
}

/// Persists what the adapter launched while still `resuming`, so a crash can reattach or fence it.
pub fn record_launch(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    launch: &SessionLaunch,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Resuming)?;
    let current = require(tx.sql, key)?;
    let handle = cas(
        tx,
        key,
        expected,
        Some(LaunchMarker::Spawning),
        &launch_columns_for(tx, &current, launch),
    )?;
    record_process(tx, key, launch, expected.session_gen);
    Ok(handle)
}

/// `launch_columns`, plus the replay baseline when `current` had no native session: the `fresh:` watermark it discarded history through, else 0.
fn launch_columns_for(
    tx: &Tx,
    current: &SessionHandle,
    launch: &SessionLaunch,
) -> Vec<(&'static str, Value)> {
    let mut set = launch_columns(launch);
    if current.external_session_id.is_none() {
        set.push((
            "last_delivered_ordinal",
            Value::Integer(effective_fresh_watermark(tx, current).unwrap_or(0)),
        ));
    }
    set
}

fn launch_columns(launch: &SessionLaunch) -> Vec<(&'static str, Value)> {
    vec![
        (
            "external_session_id",
            Value::Text(launch.external_session_id.clone()),
        ),
        (
            "control_channel_uri",
            text(launch.control_channel_uri.as_deref()),
        ),
        (
            "process_group_token",
            text(launch.process_group_token.as_deref()),
        ),
        (
            "session_bind_token",
            Value::Text(launch.session_bind_token.clone()),
        ),
    ]
}

/// `resuming → warm` (`running`) with the confirmed launch; refused while the agent is admission-fenced (H6).
pub fn commit_resumed(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
    launch: &SessionLaunch,
    now_ms: i64,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Resuming)?;
    if crate::process::admission_fenced(tx.state(), &key.agent_id) {
        return Err(StoreError::Blocked(ResumeFence::Revoking.into()));
    }
    let current = require(tx.sql, key)?;
    let mut set = launch_columns_for(tx, &current, launch);
    set.extend([
        ("state", state(HandleState::Warm)),
        ("launch_marker_state", marker(LaunchMarker::Running)),
        ("last_activity_ms", Value::Integer(now_ms)),
        ("checkpoint_ref", Value::Null),
    ]);
    let handle = cas(tx, key, expected, None, &set)?;
    record_process(tx, key, launch, expected.session_gen);
    Ok(handle)
}

/// `resuming → hibernated` (`closed` for a first launch, `idle`) when the launch provably never started; a failed retry holds instead.
pub fn revert_unstarted(
    tx: &mut Tx,
    key: &SessionKey,
    expected: Fence,
) -> Result<SessionHandle, StoreError> {
    check_state(key, expected, HandleState::Resuming)?;
    let current = require_fence(tx, key, expected)?;
    if current.is_retry_attempt() {
        return hold(tx, key, expected, false);
    }
    if let Some(source) = reserved_retired_source(tx, &current)? {
        return unreserve_relaunch(tx, &current, &source);
    }
    let handle = cas(
        tx,
        key,
        expected,
        None,
        &[
            ("state", state(current.unstarted_state())),
            ("launch_marker_state", marker(LaunchMarker::Idle)),
        ],
    )?;
    forget_process(tx, key);
    Ok(handle)
}

/// The row, if it is still at `expected`; checked before a multi-write transition so a stale fence writes nothing.
fn require_fence(tx: &Tx, key: &SessionKey, expected: Fence) -> Result<SessionHandle, StoreError> {
    let current = require(tx.sql, key)?;
    match current.fence() == expected {
        true => Ok(current),
        false => Err(StoreError::StaleFence {
            key: key.clone(),
            expected,
        }),
    }
}

fn check_state(key: &SessionKey, expected: Fence, required: HandleState) -> Result<(), StoreError> {
    if expected.state == required {
        Ok(())
    } else {
        Err(StoreError::StaleFence {
            key: key.clone(),
            expected,
        })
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

/// Test and seeding helper: writes a handle row verbatim (upsert).
pub fn put_handle(tx: &Tx, handle: &SessionHandle) -> Result<(), StoreError> {
    tx.sql.execute(
        &format!(
            "INSERT OR REPLACE INTO session_handles ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"
        ),
        params![
            handle.key.agent_id,
            handle.key.harness_key,
            handle.key.provider_key,
            handle.key.account_key,
            handle.external_session_id,
            handle.state.as_str(),
            handle.process_gen,
            handle.session_gen,
            handle.resume_attempt_id,
            handle.launch_marker.as_str(),
            handle.control_channel_uri,
            handle.process_group_token,
            handle.session_bind_token,
            handle.last_delivered_ordinal,
            handle.last_activity_ms,
            handle.checkpoint_ref,
        ],
    )?;
    Ok(())
}

/// Test and seeding helper: makes `key` the agent's live pin, bumping the pin generation.
pub fn put_live_pin(tx: &mut Tx, key: &SessionKey) {
    let generation = tx
        .get::<v1::Pin>(&key.agent_id)
        .map_or(1, |pin| pin.generation + 1);
    let pin = v1::Pin {
        r#ref: Some(tx.make_ref("pins", &key.agent_id, generation)),
        agent_id: key.agent_id.clone(),
        route: Some(v1::RouteTarget {
            harness_key: key.harness_key.clone(),
            ..Default::default()
        }),
        account_key: key.account_key.clone(),
        generation,
        ..Default::default()
    };
    tx.put(pin);
}

/// Test and seeding helper: records the verified process identity a handle's session runs as.
pub fn put_session_process(
    tx: &mut Tx,
    key: &SessionKey,
    launch: &SessionLaunch,
    session_gen: i64,
) {
    record_process(tx, key, launch, session_gen);
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_support {
    //! Seeding and whole-daemon reads for tests that open an [`AkortDaemon`].

    use std::collections::BTreeSet;
    use std::sync::Arc;

    use akort_proto::v1::{self, IssueCode};

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::error::issue;
    pub use crate::test_support::{TempDir, key};

    pub fn clock() -> Arc<ManualClock> {
        Arc::new(ManualClock::new(crate::fixture::at(10, 0)))
    }

    pub fn open(dir: &TempDir, clock: Arc<ManualClock>) -> Arc<AkortDaemon> {
        AkortDaemon::open(DaemonConfig::new(&dir.0).with_clock(clock)).expect("open daemon")
    }

    /// Makes `key` its agent's live pin.
    pub async fn pin(daemon: &AkortDaemon, key: &SessionKey) {
        let key = key.clone();
        write(daemon, move |tx| {
            put_live_pin(tx, &key);
            Ok(())
        })
        .await
        .expect("pin");
    }

    pub fn handle(key: &SessionKey, state: HandleState) -> SessionHandle {
        SessionHandle {
            key: key.clone(),
            external_session_id: Some(format!("ext-{}", key.account_key)),
            state,
            process_gen: 1,
            session_gen: 1,
            resume_attempt_id: None,
            launch_marker: LaunchMarker::Idle,
            control_channel_uri: None,
            process_group_token: None,
            session_bind_token: None,
            last_delivered_ordinal: 0,
            last_activity_ms: 0,
            checkpoint_ref: None,
        }
    }

    pub async fn seed_agent(daemon: &AkortDaemon, agent_id: &str, state: v1::AgentState) {
        let id = agent_id.to_owned();
        write(daemon, move |tx| {
            let agent = v1::Agent {
                r#ref: Some(tx.make_ref("agents", &id, 1)),
                state: Some(state as i32),
                ..Default::default()
            };
            tx.put(agent);
            Ok(())
        })
        .await
        .expect("seed agent");
    }

    pub async fn seed(daemon: &AkortDaemon, handle: SessionHandle) {
        write(daemon, move |tx| put_handle(tx, &handle))
            .await
            .expect("seed handle");
    }

    pub async fn get(daemon: &AkortDaemon, key: &SessionKey) -> SessionHandle {
        let key = key.clone();
        daemon
            .query_ledger(move |sql| Ok(load(sql, &key)))
            .await
            .expect("read")
            .expect("load")
            .expect("handle exists")
    }

    pub(crate) async fn put_session(daemon: &AkortDaemon, agent_id: &str, state: HandleState) {
        let handle = SessionHandle {
            key: SessionKey {
                agent_id: agent_id.into(),
                harness_key: "codex".into(),
                provider_key: "openai".into(),
                account_key: "acct-admission".into(),
            },
            external_session_id: Some("ext-admission".into()),
            state,
            process_gen: 1,
            session_gen: 1,
            resume_attempt_id: None,
            launch_marker: LaunchMarker::Idle,
            control_channel_uri: None,
            process_group_token: None,
            session_bind_token: None,
            last_delivered_ordinal: 0,
            last_activity_ms: 0,
            checkpoint_ref: None,
        };
        daemon
            .host(move |tx| put_handle(tx, &handle).map_err(|_| issue(IssueCode::Unsupported)))
            .await
            .expect("host")
            .expect("put handle");
    }

    /// Every row of every agent's thread.
    pub(crate) fn agent_rows(daemon: &AkortDaemon) -> Vec<v1::TranscriptItem> {
        let threads: BTreeSet<String> = daemon.read(|state| {
            let agents = state.tables.agents.values();
            agents.map(|agent| agent.thread_id.clone()).collect()
        });
        threads
            .iter()
            .flat_map(|thread| daemon.transcript_rows(thread).expect("transcript rows"))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use akort_proto::v1;

    use super::test_support::*;
    use super::*;

    async fn apply<R: Send + 'static>(
        daemon: &AkortDaemon,
        decide: impl FnOnce(&mut Tx) -> Result<R, StoreError> + Send + 'static,
    ) -> Result<R, StoreError> {
        write(daemon, decide).await
    }

    #[tokio::test]
    async fn transitions_advance_gens_and_reject_stale_fences() {
        let dir = TempDir::new("store-cas");
        let daemon = open(&dir, clock());
        let k = key("a1", "claude", "acct");
        seed(&daemon, handle(&k, HandleState::Warm)).await;
        pin(&daemon, &k).await;
        let warm = get(&daemon, &k).await.fence();

        let kk = k.clone();
        let hibernating = apply(&daemon, move |tx| {
            begin_hibernate(tx, &kk, warm, turn_fence(tx, &kk.agent_id))
        })
        .await
        .unwrap();
        assert_eq!(
            (hibernating.state, hibernating.process_gen),
            (HandleState::Hibernating, 2)
        );
        let kk = k.clone();
        assert!(matches!(
            apply(&daemon, move |tx| begin_hibernate(
                tx,
                &kk,
                warm,
                turn_fence(tx, &kk.agent_id)
            ))
            .await,
            Err(StoreError::StaleFence { .. })
        ));

        let (kk, f) = (k.clone(), hibernating.fence());
        apply(&daemon, move |tx| record_checkpoint(tx, &kk, f, "ckpt-1"))
            .await
            .unwrap();
        let kk = k.clone();
        assert!(matches!(
            apply(&daemon, move |tx| {
                let turn = turn_fence(tx, &kk.agent_id);
                commit_hibernated(tx, &kk, f, "other", turn)
            })
            .await,
            Err(StoreError::StaleFence { .. })
        ));
        let kk = k.clone();
        let hibernated = apply(&daemon, move |tx| {
            let turn = turn_fence(tx, &kk.agent_id);
            commit_hibernated(tx, &kk, f, "ckpt-1", turn)
        })
        .await
        .unwrap();
        assert_eq!(
            (
                hibernated.state,
                hibernated.launch_marker,
                hibernated.checkpoint_ref.as_deref()
            ),
            (HandleState::Hibernated, LaunchMarker::Idle, Some("ckpt-1"))
        );

        let (kk, f) = (k.clone(), hibernated.fence());
        let resuming = apply(&daemon, move |tx| reserve_resume(tx, &kk, f, false))
            .await
            .unwrap();
        assert_eq!(
            (resuming.state, resuming.session_gen, resuming.launch_marker),
            (HandleState::Resuming, 2, LaunchMarker::PreSpawn)
        );
        assert!(resuming.resume_attempt_id.is_some() && !resuming.is_retry_attempt());

        let (kk, f) = (k.clone(), resuming.fence());
        assert!(matches!(
            apply(&daemon, move |tx| {
                let turn = turn_fence(tx, &kk.agent_id);
                mark_spawning(tx, &kk, f, turn, None)
            })
            .await,
            Ok(Spawn::Authorized(_))
        ));
        let kk = k.clone();
        assert!(matches!(
            apply(&daemon, move |tx| {
                let turn = turn_fence(tx, &kk.agent_id);
                mark_spawning(tx, &kk, f, turn, None)
            })
            .await,
            Err(StoreError::StaleFence { .. })
        ));
        let launch = SessionLaunch {
            pid: None,
            start_identity: None,
            external_session_id: "ext-new".into(),
            control_channel_uri: None,
            session_bind_token: "bind".into(),
            process_group_token: None,
        };
        let kk = k.clone();
        let warm = apply(&daemon, move |tx| {
            record_launch(tx, &kk, f, &launch)?;
            commit_resumed(tx, &kk, f, &launch, 42)
        })
        .await
        .unwrap();
        assert_eq!(
            (
                warm.state,
                warm.launch_marker,
                warm.last_activity_ms,
                warm.external_session_id.as_deref()
            ),
            (
                HandleState::Warm,
                LaunchMarker::Running,
                42,
                Some("ext-new")
            )
        );
    }

    #[tokio::test]
    async fn concurrent_reservations_admit_exactly_one() {
        let dir = TempDir::new("store-reserve");
        let daemon = open(&dir, clock());
        let k = key("a1", "claude", "acct");
        seed(&daemon, handle(&k, HandleState::Hibernated)).await;
        pin(&daemon, &k).await;
        let fence = get(&daemon, &k).await.fence();
        let (k1, k2) = (k.clone(), k.clone());
        let (first, second) = tokio::join!(
            apply(&daemon, move |tx| reserve_resume(tx, &k1, fence, false)),
            apply(&daemon, move |tx| reserve_resume(tx, &k2, fence, false)),
        );
        let wins = [&first, &second].iter().filter(|r| r.is_ok()).count();
        assert_eq!(wins, 1, "{first:?} {second:?}");
        assert_eq!(get(&daemon, &k).await.session_gen, 2);
    }

    /// A hold keeps `spawning` only while that launch may run: a retry proven unstarted resets it.
    #[tokio::test]
    async fn a_hold_keeps_spawning_only_for_a_launch_that_may_run() {
        let dir = TempDir::new("store-hold-marker");
        let daemon = open(&dir, clock());
        let k = key("a1", "claude", "acct");
        for (proven_unstarted, marker) in
            [(true, LaunchMarker::Idle), (false, LaunchMarker::Spawning)]
        {
            seed(&daemon, handle(&k, HandleState::Hibernated)).await;
            pin(&daemon, &k).await;
            let kk = k.clone();
            let held = apply(&daemon, move |tx| {
                let h = load(tx.sql, &kk)?.unwrap();
                let reserved = reserve_resume(tx, &kk, h.fence(), true)?;
                let turn = turn_fence(tx, &kk.agent_id);
                let Spawn::Authorized(spawning) =
                    mark_spawning(tx, &kk, reserved.fence(), turn, None)?
                else {
                    panic!("authorized");
                };
                match proven_unstarted {
                    true => revert_unstarted(tx, &kk, spawning.fence()),
                    false => hold_for_recovery(tx, &kk, spawning.fence()),
                }
            })
            .await
            .unwrap();
            assert_eq!(
                (held.state, held.launch_marker),
                (HandleState::RecoveryHold, marker)
            );
        }
    }

    #[tokio::test]
    async fn revert_unstarted_retries_once_then_holds() {
        let dir = TempDir::new("store-revert");
        let daemon = open(&dir, clock());
        let k = key("a1", "claude", "acct");
        seed(&daemon, handle(&k, HandleState::Hibernated)).await;
        pin(&daemon, &k).await;
        for (retry, expected) in [
            (false, HandleState::Hibernated),
            (true, HandleState::RecoveryHold),
        ] {
            let kk = k.clone();
            let reverted = apply(&daemon, move |tx| {
                let h = load(tx.sql, &kk)?.unwrap();
                let reserved = reserve_resume(tx, &kk, h.fence(), retry)?;
                revert_unstarted(tx, &kk, reserved.fence())
            })
            .await
            .unwrap();
            assert_eq!(
                (reverted.state, reverted.launch_marker),
                (expected, LaunchMarker::Idle)
            );
        }
    }

    #[tokio::test]
    async fn admission_holds_while_hibernating_and_in_recovery() {
        let dir = TempDir::new("store-admission");
        let daemon = open(&dir, clock());
        let (k, other) = (key("a1", "claude", "acct"), key("a2", "claude", "acct"));
        seed(&daemon, handle(&k, HandleState::Warm)).await;
        seed(&daemon, handle(&other, HandleState::Hibernating)).await;

        let kk = k.clone();
        let (before, during) = apply(&daemon, move |tx| {
            let before = admission(tx, "a1");
            let h = load(tx.sql, &kk)?.unwrap();
            begin_hibernate(tx, &kk, h.fence(), turn_fence(tx, &kk.agent_id))?;
            Ok((before, admission(tx, "a1")))
        })
        .await
        .unwrap();
        assert_eq!(before, Admission::Admit);
        assert_eq!(
            during,
            Admission::Hold {
                reason: HoldReason::Hibernating
            }
        );

        let kk = k.clone();
        let settled = apply(&daemon, move |tx| {
            let h = load(tx.sql, &kk)?.unwrap();
            record_checkpoint(tx, &kk, h.fence(), "c")?;
            let turn = turn_fence(tx, &kk.agent_id);
            commit_hibernated(tx, &kk, h.fence(), "c", turn)?;
            Ok(admission(tx, "a1"))
        })
        .await
        .unwrap();
        assert_eq!(settled, Admission::Admit);

        let kk = other.clone();
        let held = apply(&daemon, move |tx| {
            let h = load(tx.sql, &kk)?.unwrap();
            hold_for_recovery(tx, &kk, h.fence())?;
            Ok(admission(tx, "a2"))
        })
        .await
        .unwrap();
        assert_eq!(
            held,
            Admission::Hold {
                reason: HoldReason::RecoveryHold
            }
        );
    }

    #[tokio::test]
    async fn quiescence_blocks_on_effects_leases_approvals_and_commands() {
        let dir = TempDir::new("store-quiescence");
        let daemon = open(&dir, clock());
        let busy = |daemon: &Arc<AkortDaemon>| {
            let daemon = daemon.clone();
            async move { apply(&daemon, |tx| Ok(quiescence(tx, "a1"))).await.unwrap() }
        };
        assert_eq!(busy(&daemon).await, Ok(()));

        apply(&daemon, |tx| {
            tx.sql.execute(
                "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor) VALUES ('e1', 'm', 'agents', 'a1', 1, 'claimed', 1)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(busy(&daemon).await, Err(Busy::UnsettledEffects(1)));
        apply(&daemon, |tx| {
            tx.sql
                .execute("UPDATE effect_ledger SET state = 'settled'", [])?;
            let lease = v1::Lease {
                r#ref: Some(tx.make_ref("leases", "l1", 1)),
                holder_id: "a1".into(),
                ..Default::default()
            };
            tx.put(lease);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(busy(&daemon).await, Err(Busy::Leases(1)));
        apply(&daemon, |tx| {
            tx.remove::<v1::Lease>("l1");
            let request = v1::OwnerRequest {
                r#ref: Some(tx.make_ref("requests", "r1", 1)),
                source_id: "a1".into(),
                ..Default::default()
            };
            tx.put(request);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(busy(&daemon).await, Err(Busy::PendingApprovals(1)));
        apply(&daemon, |tx| {
            tx.remove::<v1::OwnerRequest>("r1");
            let process = v1::OwnedProcess {
                r#ref: Some(tx.make_ref("processes", "cargo-1", 1)),
                agent_id: "a1".into(),
                pid: 1,
                start_identity: "x".into(),
                ..Default::default()
            };
            tx.put(process);
            let session = SessionLaunch {
                pid: Some(2),
                start_identity: Some("y".into()),
                external_session_id: "s".into(),
                control_channel_uri: None,
                session_bind_token: "b".into(),
                process_group_token: None,
            };
            put_session_process(tx, &key("a1", "claude", "acct"), &session, 1);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(busy(&daemon).await, Err(Busy::BackgroundCommands(1)));
    }

    #[tokio::test]
    async fn failed_decision_rolls_back_every_write() {
        let dir = TempDir::new("store-rollback");
        let daemon = open(&dir, clock());
        let k = key("a1", "claude", "acct");
        seed(&daemon, handle(&k, HandleState::Warm)).await;
        pin(&daemon, &k).await;
        let kk = k.clone();
        let failed = apply(&daemon, move |tx| -> Result<(), StoreError> {
            let h = load(tx.sql, &kk)?.unwrap();
            begin_hibernate(tx, &kk, h.fence(), turn_fence(tx, &kk.agent_id))?;
            Err(StoreError::NotFound(kk))
        })
        .await;
        assert!(matches!(failed, Err(StoreError::NotFound(_))));
        assert_eq!(
            get(&daemon, &k).await.fence(),
            handle(&k, HandleState::Warm).fence()
        );
    }

    #[tokio::test]
    async fn admission_for_reads_any_connection_and_fails_closed() {
        let dir = TempDir::new("store-admission-for");
        let daemon = open(&dir, clock());
        seed(
            &daemon,
            handle(&key("a1", "claude", "x"), HandleState::Warm),
        )
        .await;
        seed(
            &daemon,
            handle(&key("a1", "claude", "y"), HandleState::Resuming),
        )
        .await;
        seed(
            &daemon,
            handle(&key("a2", "claude", "x"), HandleState::Hibernated),
        )
        .await;
        let (a1, a2) = daemon
            .query_ledger(|sql| Ok((admission_for(sql, "a1"), admission_for(sql, "a2"))))
            .await
            .unwrap();
        assert_eq!(
            a1,
            Admission::Hold {
                reason: HoldReason::Resuming
            }
        );
        assert_eq!(a2, Admission::Admit);
        let empty = Connection::open_in_memory().unwrap();
        assert_eq!(
            admission_for(&empty, "a1"),
            Admission::Hold {
                reason: HoldReason::Unavailable
            }
        );
    }

    #[tokio::test]
    async fn account_scoped_handles_stay_separate() {
        let dir = TempDir::new("store-accounts");
        let daemon = open(&dir, clock());
        let (a, b) = (key("a1", "claude", "acct-a"), key("a1", "claude", "acct-b"));
        let launch = |id: &str| SessionLaunch {
            pid: Some(7),
            start_identity: Some(format!("{id}@boot")),
            external_session_id: id.into(),
            control_channel_uri: None,
            session_bind_token: "b".into(),
            process_group_token: None,
        };
        let (la, lb) = (launch("sa"), launch("sb"));
        let (ka, kb) = (a.clone(), b.clone());
        apply(&daemon, move |tx| {
            create_warm(tx, &ka, &la, 1)?;
            create_warm(tx, &kb, &lb, 2)?;
            assert!(matches!(
                create_warm(tx, &ka, &la, 3),
                Err(StoreError::Exists(_))
            ));
            assert_eq!(session_process(tx, &ka).unwrap().start_identity, "sa@boot");
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            get(&daemon, &a).await.external_session_id.as_deref(),
            Some("sa")
        );
        assert_eq!(
            get(&daemon, &b).await.external_session_id.as_deref(),
            Some("sb")
        );
        let all = daemon
            .query_ledger(|sql| Ok(list_for_agent(sql, "a1")))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(all.len(), 2);
    }

    /// Seeds an owner-staged long message the transcript truncated, plus a pending handoff packet for `k`.
    async fn seed_long_owner_message(daemon: &AkortDaemon, k: &SessionKey, body: String) {
        let k = k.clone();
        apply(daemon, move |tx| {
            let thread_id = "thread-a1".to_owned();
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &k.agent_id, 1)),
                thread_id: thread_id.clone(),
                ..Default::default()
            });
            let target = v1::Target {
                environment_id: tx.env.to_owned(),
                thread_id: Some(thread_id.clone()),
                entity_id: Some(k.agent_id.clone()),
                ..Default::default()
            };
            let staged = crate::state::StagedBinding {
                principal_id: "owner-device".into(),
                environment_id: tx.env.to_owned(),
                target_key: crate::staging::target_key(&target),
            };
            tx.internal()
                .staged_bindings
                .insert("batch-1".into(), staged);
            tx.sql.execute(
                "INSERT INTO staged_batches (batch_id, purpose, digest, body, sealed_cursor) VALUES ('batch-1', ?1, ?2, ?3, 1)",
                params![
                    v1::StagePurpose::MessageBody as i32,
                    crate::staging::digest(body.as_bytes()),
                    body.as_bytes()
                ],
            )?;
            let continuation = tx.make_ref(crate::staging::STAGED_BATCH_KIND, "batch-1", 1);
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "item-1", 1)),
                thread_id: thread_id.clone(),
                ordinal: 1,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    text: body[..64].to_owned(),
                    continuation_ref: Some(continuation),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                    ..Default::default()
                })),
                ..Default::default()
            });
            tx.sql.execute(
                "INSERT INTO handoff_packets (packet_id, thread_id, from_generation, to_generation, covered_from, covered_to, artifact_ref) VALUES (?1, ?2, 1, 2, 1, 1, ?3)",
                params![
                    format!("{}1", handoff::packet_prefix(&k)),
                    thread_id,
                    format!("{TRANSCRIPT_ARTIFACT_PREFIX}{thread_id}")
                ],
            )?;
            put_handle(tx, &handle(&k, HandleState::Warm))
        })
        .await
        .unwrap();
    }

    fn next_turn() -> TurnAttempt {
        TurnAttempt {
            intent_key: "i".into(),
            turn_id: "turn-next".into(),
            turn_generation: 1,
        }
    }

    #[tokio::test]
    async fn replay_reads_an_owner_staged_body_above_the_inline_limit_as_host() {
        let dir = TempDir::new("store-replay-long");
        let daemon = open(&dir, clock());
        let k = key("a1", "claude", "acct");
        let body = "x".repeat(64 * 1024 + 10);
        seed_long_owner_message(&daemon, &k, body.clone()).await;
        let kk = k.clone();
        let replay = apply(&daemon, move |tx| pending_replay(tx, &kk, &next_turn()))
            .await
            .unwrap()
            .expect("pending");
        assert_eq!(replay.messages.len(), 1);
        assert_eq!(replay.messages[0].text, body);
        assert_eq!(replay.messages[0].role, ReplayRole::Owner);

        apply(&daemon, |tx| {
            tx.sql
                .execute("UPDATE staged_batches SET body = X'00'", [])?;
            Ok(())
        })
        .await
        .unwrap();
        assert!(matches!(
            apply(&daemon, move |tx| pending_replay(tx, &k, &next_turn())).await,
            Err(StoreError::Corrupt(_))
        ));
    }

    fn text_item(
        thread_id: &str,
        ordinal: u64,
        turn_id: &str,
        role: v1::TranscriptSpeakerRole,
        text: &str,
    ) -> v1::TranscriptItem {
        v1::TranscriptItem {
            thread_id: thread_id.into(),
            ordinal,
            turn_id: turn_id.into(),
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                text: text.into(),
                author_role: Some(role as i32),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn transcript_replay_honours_bounds_and_skips_undelivered_wakes() {
        let dir = TempDir::new("store-transcript-replay");
        let daemon = open(&dir, clock());
        let k = key("a1", "claude", "acct");
        apply(&daemon, |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "a1", 1)),
                thread_id: "th".into(),
                ..Default::default()
            });
            use v1::TranscriptSpeakerRole::*;
            let items = [
                text_item("th", 1, "t1", TranscriptSpeakerOwner, "before"),
                text_item("th", 2, "t1", TranscriptSpeakerAgent, "first"),
                text_item("th", 3, "", TranscriptSpeakerSystem, "undelivered wake"),
                text_item("th", 4, "t2", TranscriptSpeakerSystem, "delivered notice"),
                text_item("th", 5, "t2", TranscriptSpeakerOwner, "last"),
                text_item("th", 6, "t3", TranscriptSpeakerAgent, "after"),
                text_item("other", 3, "t1", TranscriptSpeakerAgent, "other thread"),
            ];
            for (i, mut item) in items.into_iter().enumerate() {
                item.r#ref = Some(tx.make_ref("transcript", &format!("item-{i}"), 1));
                tx.put(item);
            }
            Ok(())
        })
        .await
        .unwrap();
        let replay = apply(&daemon, move |tx| transcript_replay(tx, &k, 2, 5))
            .await
            .unwrap();
        let got: Vec<(i64, &str)> = replay
            .iter()
            .map(|m| (m.ordinal, m.text.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![(2, "first"), (4, "delivered notice"), (5, "last")]
        );
        assert_eq!(replay[2].role, ReplayRole::Owner);
    }

    const RESTART: &str = "restart:a1";

    /// A warm gen-1 session on the live pin, a claimed restart row at claim generation 3, and its launch.
    async fn delivery_rig(
        daemon: &AkortDaemon,
        k: &SessionKey,
    ) -> (DispatchAuthorization, SessionLaunch) {
        let kk = k.clone();
        apply(daemon, move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &kk.agent_id, 1)),
                thread_id: "th".into(),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            tx.internal()
                .agents
                .entry(kk.agent_id.clone())
                .or_default()
                .turn_generation = 1;
            put_live_pin(tx, &kk);
            put_handle(
                tx,
                &SessionHandle {
                    session_bind_token: Some("bind-1".into()),
                    ..handle(&kk, HandleState::Warm)
                },
            )?;
            tx.enqueue(
                RESTART,
                crate::mission::OUTBOX_KIND_RESTART_AGENT,
                ("agents", &kk.agent_id),
                b"{\"kind\":\"restart_agent\"}".to_vec(),
            );
            Ok(())
        })
        .await
        .unwrap();
        apply(daemon, |tx| {
            tx.sql.execute(
                "UPDATE outbox SET state = 'claimed', claim_generation = 3 WHERE intent_key = ?1",
                [RESTART],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let auth = DispatchAuthorization {
            agent_id: k.agent_id.clone(),
            key: Some(k.clone()),
            turn_gen: 1,
            pin_gen: 1,
            session_gen: 1,
        };
        let launch = SessionLaunch {
            pid: None,
            start_identity: None,
            external_session_id: format!("ext-{}", k.account_key),
            control_channel_uri: None,
            session_bind_token: "bind-1".into(),
            process_group_token: None,
        };
        (auth, launch)
    }

    fn seed_attempt(k: &SessionKey) -> ActiveAttempt {
        ActiveAttempt {
            intent_key: RESTART.into(),
            turn_id: "t1".into(),
            turn_generation: 1,
            kind: crate::state::AttemptKind::Seed,
            key: crate::state::AttemptKey {
                harness_key: k.harness_key.clone(),
                provider_key: k.provider_key.clone(),
                account_key: k.account_key.clone(),
            },
            session_gen: 1,
            session_bind_token: "bind-1".into(),
            pin_generation: 1,
            phase: AttemptPhase::Reserved,
        }
    }

    fn seeding(k: &SessionKey) -> RestartProgress {
        RestartProgress {
            phase: RestartPhase::Seeding(crate::mission::SeedDelivery {
                attempt: seed_attempt(k),
                delivered_through: 4,
            }),
            seed_attempts: 1,
        }
    }

    async fn reserve(
        daemon: &AkortDaemon,
        k: &SessionKey,
        auth: &DispatchAuthorization,
        launch: &SessionLaunch,
        claim_generation: u64,
    ) -> Result<(), StoreError> {
        reserve_with(daemon, k, auth, launch, claim_generation, true).await
    }

    async fn reserve_with(
        daemon: &AkortDaemon,
        k: &SessionKey,
        auth: &DispatchAuthorization,
        launch: &SessionLaunch,
        claim_generation: u64,
        stamp: bool,
    ) -> Result<(), StoreError> {
        let (k, auth, launch) = (k.clone(), auth.clone(), launch.clone());
        apply(daemon, move |tx| {
            let claim = OutboxClaim {
                intent_key: RESTART.into(),
                claim_generation,
            };
            let progress = seeding(&k);
            reserve_delivery(
                tx,
                &auth,
                &k,
                1,
                &launch,
                &claim,
                seed_attempt(&k),
                stamp.then_some(&progress),
            )?
            .map_err(StoreError::Blocked)
        })
        .await
    }

    async fn reserved_state(
        daemon: &AkortDaemon,
    ) -> (Option<ActiveAttempt>, Option<RestartProgress>) {
        apply(daemon, |tx| {
            Ok((
                tx.internal_ref().agents["a1"].active_attempt.clone(),
                restart_row(tx, RESTART)?.and_then(|row| row.envelopes.progress),
            ))
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn reserve_delivery_rejects_revoked_lease_and_stale_claim() {
        let dir = TempDir::new("store-reserve-delivery");
        let daemon = open(&dir, clock());
        let k = key("a1", "codex", "acct");
        let (auth, launch) = delivery_rig(&daemon, &k).await;

        assert_eq!(
            reserve(&daemon, &k, &auth, &launch, 2).await,
            Err(StoreError::Blocked(DispatchBlock::FenceMoved))
        );
        assert_eq!(
            reserve_with(&daemon, &k, &auth, &launch, 2, false).await,
            Err(StoreError::Blocked(DispatchBlock::FenceMoved)),
            "without a progress stamp the claim check alone fences a stale claim"
        );
        assert_eq!(reserved_state(&daemon).await, (None, None));

        apply(&daemon, |tx| {
            tx.put(v1::Lease {
                r#ref: Some(tx.make_ref("leases", "lease-1", 1)),
                holder_id: "a1".into(),
                revoking: true,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            reserve(&daemon, &k, &auth, &launch, 3).await,
            Err(StoreError::Blocked(DispatchBlock::AdmissionFenced))
        );
        assert_eq!(reserved_state(&daemon).await, (None, None));

        apply(&daemon, |tx| {
            tx.remove::<v1::Lease>("lease-1");
            Ok(())
        })
        .await
        .unwrap();
        reserve(&daemon, &k, &auth, &launch, 3).await.unwrap();
        assert_eq!(
            reserved_state(&daemon).await,
            (Some(seed_attempt(&k)), Some(seeding(&k)))
        );
    }

    #[tokio::test]
    async fn retire_carries_the_fresh_watermark_to_the_retired_row() {
        let dir = TempDir::new("store-retire-fresh");
        let daemon = open(&dir, clock());
        let k = key("a1", "codex", "acct");
        delivery_rig(&daemon, &k).await;
        apply(&daemon, |tx| {
            tx.sql
                .execute("UPDATE session_handles SET checkpoint_ref = 'fresh:7'", [])?;
            Ok(())
        })
        .await
        .unwrap();
        let claim = OutboxClaim {
            intent_key: RESTART.into(),
            claim_generation: 3,
        };

        let retiring = apply(&daemon, {
            let (k, claim) = (k.clone(), claim.clone());
            move |tx| {
                let source = require(tx.sql, &k)?.fence();
                begin_retire(tx, &k, source, turn_fence(tx, &k.agent_id), &claim)
            }
        })
        .await
        .unwrap();
        assert_eq!(retiring_intent(&retiring).as_deref(), Some(RESTART));
        assert_eq!(retiring.checkpoint().fresh, Some(7));

        let retired = apply(&daemon, {
            let k = k.clone();
            move |tx| {
                commit_retired(
                    tx,
                    &k,
                    retiring.fence(),
                    turn_fence(tx, &k.agent_id),
                    &claim,
                )
            }
        })
        .await
        .unwrap();
        assert_eq!(retired.state, HandleState::Hibernated);
        assert_eq!(retired.external_session_id, None);
        assert_eq!(retired.checkpoint_ref.as_deref(), Some("fresh:7"));
    }

    #[test]
    fn retire_marker_decodes_a_command_id_that_ends_like_a_watermark() {
        let plain = CheckpointRef::parse("retire:restart:a@fresh:3");
        assert_eq!(plain.retire.as_deref(), Some("restart:a@fresh:3"));
        assert_eq!(plain.fresh, None);
        let carried = CheckpointRef::parse("retire:fresh=7;restart:a@fresh:3");
        assert_eq!(carried.retire.as_deref(), Some("restart:a@fresh:3"));
        assert_eq!(carried.fresh, Some(7));
    }

    #[test]
    fn checkpoint_grammar_round_trips_every_composition() {
        let native = "checkpoints/c.json#sha256:ab";
        for raw in [
            native.to_owned(),
            format!("fresh:7|{native}"),
            "fresh:7".to_owned(),
            "handoff:p1".to_owned(),
            "fresh:7|handoff:p1".to_owned(),
            "retire:restart:a".to_owned(),
            "retire:fresh=7;restart:a".to_owned(),
        ] {
            assert_eq!(
                CheckpointRef::parse(&raw).encode().as_deref(),
                Some(raw.as_str()),
                "{raw}"
            );
        }
        let both = CheckpointRef::parse(&format!("fresh:7|{native}"));
        assert_eq!(
            (both.fresh, both.native.as_deref()),
            (Some(7), Some(native))
        );
        let handoff = CheckpointRef::parse("fresh:7|handoff:p1");
        assert_eq!(
            (handoff.fresh, handoff.handoff.as_deref()),
            (Some(7), Some("p1"))
        );
        assert_eq!(
            CheckpointRef::parse("fresh:x").native.as_deref(),
            Some("fresh:x")
        );
        assert_eq!(CheckpointRef::default().encode(), None);
    }

    #[tokio::test]
    async fn hibernation_and_an_abandoned_retire_keep_the_fresh_watermark() {
        let dir = TempDir::new("store-hibernate-fresh");
        let daemon = open(&dir, clock());
        let k = key("a1", "codex", "acct");
        delivery_rig(&daemon, &k).await;
        apply(&daemon, |tx| {
            tx.sql
                .execute("UPDATE session_handles SET checkpoint_ref = 'fresh:7'", [])?;
            Ok(())
        })
        .await
        .unwrap();
        apply(&daemon, |tx| {
            tx.sql.execute(
                "UPDATE outbox SET state = 'done' WHERE intent_key = ?1",
                [RESTART],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let hibernated = apply(&daemon, {
            let k = k.clone();
            move |tx| {
                let turn = turn_fence(tx, &k.agent_id);
                let source = require(tx.sql, &k)?.fence();
                let hibernating = begin_hibernate(tx, &k, source, turn)?;
                assert_eq!(hibernating.checkpoint_ref.as_deref(), Some("fresh:7"));
                let recorded = record_checkpoint(tx, &k, hibernating.fence(), "state/c.json#abc")?;
                assert_eq!(
                    recorded.checkpoint_ref.as_deref(),
                    Some("fresh:7|state/c.json#abc")
                );
                commit_hibernated(tx, &k, recorded.fence(), "state/c.json#abc", turn)
            }
        })
        .await
        .unwrap();
        assert_eq!(hibernated.state, HandleState::Hibernated);
        assert_eq!(hibernated.checkpoint().fresh, Some(7));
        assert_eq!(
            hibernated.checkpoint().native.as_deref(),
            Some("state/c.json#abc")
        );
    }

    #[tokio::test]
    async fn abandoned_retire_keeps_the_fresh_watermark_and_native_session() {
        let dir = TempDir::new("store-abandon-fresh");
        let daemon = open(&dir, clock());
        let k = key("a1", "codex", "acct");
        delivery_rig(&daemon, &k).await;
        apply(&daemon, |tx| {
            tx.sql
                .execute("UPDATE session_handles SET checkpoint_ref = 'fresh:7'", [])?;
            Ok(())
        })
        .await
        .unwrap();
        let claim = OutboxClaim {
            intent_key: RESTART.into(),
            claim_generation: 3,
        };
        let kept = apply(&daemon, {
            let k = k.clone();
            move |tx| {
                let source = require(tx.sql, &k)?.fence();
                let retiring = begin_retire(tx, &k, source, turn_fence(tx, &k.agent_id), &claim)?;
                abandon_retire(tx, &k, retiring.fence())
            }
        })
        .await
        .unwrap();
        assert_eq!(kept.state, HandleState::Hibernated);
        assert!(kept.external_session_id.is_some());
        assert_eq!(kept.checkpoint_ref.as_deref(), Some("fresh:7"));
    }

    #[tokio::test]
    async fn every_handoff_fallback_writer_keeps_the_fresh_floor() {
        let dir = TempDir::new("store-handoff-fallback-fresh");
        let daemon = open(&dir, clock());
        let k = key("a1", "codex", "acct");
        delivery_rig(&daemon, &k).await;
        let floor = |daemon: &Arc<AkortDaemon>, state: &'static str, launch: &'static str| {
            let daemon = daemon.clone();
            async move {
                apply(&daemon, move |tx| {
                    tx.sql.execute(
                        "UPDATE session_handles SET checkpoint_ref = 'fresh:7', state = ?1, launch_marker_state = ?2, resume_attempt_id = 'a-1', session_bind_token = 'bind-1'",
                        [state, launch],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
            }
        };

        floor(&daemon, "warm", "running").await;
        let released = apply(&daemon, {
            let k = k.clone();
            move |tx| {
                let warm = require(tx.sql, &k)?.fence();
                release_warm(tx, &k, warm, true)
            }
        })
        .await
        .unwrap();
        assert_eq!(released.checkpoint().fresh, Some(7));
        assert!(released.checkpoint().handoff.is_some());
        assert_eq!(released.external_session_id, None);

        floor(&daemon, "resuming", "spawning").await;
        let resumed = apply(&daemon, {
            let k = k.clone();
            move |tx| {
                let resuming = require(tx.sql, &k)?.fence();
                let turn = turn_fence(tx, &k.agent_id);
                match resume_via_handoff(tx, &k, resuming, turn, true)? {
                    Spawn::Authorized(handle) => Ok(handle),
                    Spawn::Cancelled(_, block) => panic!("cancelled: {block:?}"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(resumed.checkpoint().fresh, Some(7));
        assert!(resumed.checkpoint().handoff.is_some());
    }

    #[tokio::test]
    async fn migrated_thread_meta_round_trips_and_deletes() {
        let dir = TempDir::new("store-migrated-meta");
        let daemon = open(&dir, clock());
        assert_eq!(
            migrated_thread_meta_key("agent-9"),
            "migrated_thread:agent-9"
        );
        let meta = MigratedThreadMeta {
            source_flavor: "t3code".into(),
            source_thread_id: "thread-abc".into(),
            source_provider: Some("claudeAgent".into()),
            source_model: Some("claude-sonnet".into()),
            native_session_id: Some("sess-42".into()),
            imported_through_ordinal: 12,
        };
        let meta_write = meta.clone();
        apply(&daemon, move |tx| {
            assert_eq!(read_migrated_thread_meta(tx.sql(), "agent-9"), None);
            write_migrated_thread_meta(tx.sql(), "agent-9", &meta_write)?;
            assert_eq!(
                read_migrated_thread_meta(tx.sql(), "agent-9"),
                Some(meta_write.clone())
            );
            delete_migrated_thread_meta(tx.sql(), "agent-9")?;
            assert_eq!(read_migrated_thread_meta(tx.sql(), "agent-9"), None);
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn migrated_continuation_replays_once_on_first_delivery_and_stays_bounded() {
        let dir = TempDir::new("store-migrated-replay");
        let daemon = open(&dir, clock());
        let k = key("a1", "codex", "acct");
        delivery_rig(&daemon, &k).await;

        let put_text = |tx: &mut Tx,
                        ordinal: u64,
                        turn_id: &str,
                        role: v1::TranscriptSpeakerRole,
                        text: &str| {
            let id = format!("tx-{ordinal}");
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &id, 1)),
                thread_id: "th".into(),
                turn_id: turn_id.into(),
                ordinal,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "u".into(),
                    text: text.into(),
                    author_role: Some(role as i32),
                    ..Default::default()
                })),
                ..Default::default()
            });
        };

        apply(&daemon, move |tx| {
            put_text(
                tx,
                1,
                "mig-1",
                v1::TranscriptSpeakerRole::TranscriptSpeakerOwner,
                "Please refactor the parser",
            );
            put_text(
                tx,
                2,
                "mig-1",
                v1::TranscriptSpeakerRole::TranscriptSpeakerAgent,
                "Refactored tokenizer and AST nodes.",
            );
            put_text(
                tx,
                3,
                "turn-new-1",
                v1::TranscriptSpeakerRole::TranscriptSpeakerOwner,
                "Now add unit tests",
            );
            write_migrated_thread_meta(
                tx.sql(),
                "a1",
                &MigratedThreadMeta {
                    source_flavor: "t3code".into(),
                    source_thread_id: "src-thread-1".into(),
                    source_provider: Some("codex".into()),
                    source_model: Some("gpt-5".into()),
                    native_session_id: Some("native-99".into()),
                    imported_through_ordinal: 2,
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let attempt1 = TurnAttempt {
            intent_key: "send-1".into(),
            turn_id: "turn-new-1".into(),
            turn_generation: 1,
        };
        let first = apply(&daemon, {
            let k = k.clone();
            let attempt1 = attempt1.clone();
            move |tx| prepare_delivery(tx, &k, &attempt1)
        })
        .await
        .unwrap();
        assert!(first.is_migration_continuation);
        assert_eq!(first.delivered_through, 3);
        let replay = first.replay.expect("migrated continuation replay");
        assert_eq!(replay.covered_from, 1);
        assert_eq!(replay.covered_to, 2);
        let summary = replay.summary.as_deref().expect("provenance header");
        assert!(summary.contains("Migrated from t3code (thread src-thread-1)"));
        assert!(summary.contains("native-99"));
        assert_eq!(replay.messages.len(), 2);
        assert_eq!(replay.messages[0].text, "Please refactor the parser");
        assert_eq!(
            replay.messages[1].text,
            "Refactored tokenizer and AST nodes."
        );

        apply(&daemon, {
            let k = k.clone();
            move |tx| {
                let handle = require(tx.sql, &k)?;
                commit_turn_accepted(tx, &k, handle.session_gen, first.delivered_through)?;
                put_text(
                    tx,
                    4,
                    "turn-new-2",
                    v1::TranscriptSpeakerRole::TranscriptSpeakerOwner,
                    "Follow-up turn",
                );
                Ok(())
            }
        })
        .await
        .unwrap();

        let attempt2 = TurnAttempt {
            intent_key: "send-2".into(),
            turn_id: "turn-new-2".into(),
            turn_generation: 2,
        };
        let second = apply(&daemon, {
            let k = k.clone();
            move |tx| prepare_delivery(tx, &k, &attempt2)
        })
        .await
        .unwrap();
        assert!(!second.is_migration_continuation);
        assert_eq!(second.replay, None);
    }

    #[tokio::test]
    async fn migrated_continuation_caps_large_transcripts_to_token_and_byte_budgets() {
        let dir = TempDir::new("store-migrated-budget");
        let daemon = open(&dir, clock());
        let k = key("a1", "codex", "acct");
        delivery_rig(&daemon, &k).await;

        apply(&daemon, |tx| {
            for idx in 1..=80u64 {
                let role = if idx % 2 == 1 {
                    v1::TranscriptSpeakerRole::TranscriptSpeakerOwner
                } else {
                    v1::TranscriptSpeakerRole::TranscriptSpeakerAgent
                };
                let body = format!(
                    "Message {idx}: {} with symbols !@#$%^&*() and utf8 café 日本語",
                    "word ".repeat(80)
                );
                let id = format!("big-{idx}");
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", &id, 1)),
                    thread_id: "th".into(),
                    turn_id: format!("mig-{idx}"),
                    ordinal: idx,
                    body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                        author_id: "u".into(),
                        text: body,
                        author_role: Some(role as i32),
                        ..Default::default()
                    })),
                    ..Default::default()
                });
            }
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "big-81", 1)),
                thread_id: "th".into(),
                turn_id: "turn-resume".into(),
                ordinal: 81,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "u".into(),
                    text: "Resume here".into(),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
                    ..Default::default()
                })),
                ..Default::default()
            });
            write_migrated_thread_meta(
                tx.sql(),
                "a1",
                &MigratedThreadMeta {
                    source_flavor: "claude-code".into(),
                    source_thread_id: "big-thread".into(),
                    source_provider: Some("claude".into()),
                    source_model: Some("claude-opus".into()),
                    native_session_id: None,
                    imported_through_ordinal: 80,
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let prepared = apply(&daemon, {
            let k = k.clone();
            move |tx| {
                prepare_delivery(
                    tx,
                    &k,
                    &TurnAttempt {
                        intent_key: "send-resume".into(),
                        turn_id: "turn-resume".into(),
                        turn_generation: 1,
                    },
                )
            }
        })
        .await
        .unwrap();
        assert!(prepared.is_migration_continuation);
        let replay = prepared.replay.expect("bounded continuation replay");
        assert_eq!(replay.covered_from, 1);
        assert_eq!(replay.covered_to, 80);
        assert!(!replay.messages.is_empty());
        assert_eq!(replay.messages.last().unwrap().ordinal, 80);
        assert!(
            replay
                .messages
                .windows(2)
                .all(|w| w[0].ordinal < w[1].ordinal)
        );

        let rendered = crate::harness::adapters::replay::render_replay(&replay);
        assert!(
            rendered.len() <= MIGRATION_REPLAY_MAX_BYTES,
            "rendered bytes {} > {MIGRATION_REPLAY_MAX_BYTES}",
            rendered.len()
        );
        let tokens = crate::mcp::preamble::estimate_tokens(&rendered);
        assert!(
            tokens <= MIGRATION_REPLAY_MAX_TOKENS,
            "rendered tokens {tokens} > {MIGRATION_REPLAY_MAX_TOKENS}"
        );
    }
}
