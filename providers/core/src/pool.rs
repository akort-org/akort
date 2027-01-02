//! Multiplexed harness session pool: runtime classes, adapters and warm sessions.

use std::collections::BTreeMap;

use parking_lot::Mutex;

use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_containment::process::ProcessHost;
use akort_daemon_kernel::Io;
pub use akort_daemon_kernel::redact::{bearer_spans, is_bearer_char, redact_bearers};
pub use akort_daemon_kernel::session::{
    Ended, NotRun, PoolError, Prepared, QuotaWindowSample, RuntimeClass, SessionBinding,
    SessionKey, SessionLaunch, StrayProcess, new_bind_token, process_group_token,
};
pub use akort_provider_types::launch::{
    AccountStamp, ENV_AGENT_ROLE, HandoffReplay, LaunchSpec, LaunchTicket, ReplayMessage,
    ReplayRole, TicketHold, TurnAttempt, UpstreamGrant,
};

mod fake;
mod observer;

pub use fake::{FakeAdapter, FakeCall};
pub use observer::{
    ToolCallEvent, ToolResultEvent, TurnAccepted, TurnObserver, TurnOutcome, TurnRequest,
};

pub const fn role_is_read_only(role: CanonicalRole) -> bool {
    matches!(
        role,
        CanonicalRole::Researcher
            | CanonicalRole::Reviewer
            | CanonicalRole::SpecReviewer
            | CanonicalRole::Watcher
    )
}

/// What the runtime can prove about an `intent_key` whose delivery outcome was lost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnReconcile {
    /// Accepted earlier, with the same `runtime_ack_id` `deliver_turn` returned.
    Accepted(TurnAccepted),
    /// Provably never accepted by this runtime.
    NotExecuted,
    Unknown(String),
}

/// Whether the provider path of an account answers; only reachability, never credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    Reachable,
    Unreachable,
    /// No endpoint or base to probe.
    Unsupported,
}

/// What the provider reports for a turn cancelled by its own identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled,
    AlreadyTerminal,
    /// Not provable either way; never treated as done.
    Unknown,
}

/// What a launch can promise about its process tree and the lease scope it was authorized against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchContract {
    /// Each spawn is a bubblewrap-contained tree started by the join launcher: the whole tree stays in the scope.
    Contained,
    /// Shared, in-process, remote or uncontained: the tree may live or move outside any scope.
    Uncovered,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reattached {
    pub launch: SessionLaunch,
    pub session_gen: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminateOutcome {
    /// A process was signalled; its exit is not confirmed.
    Signaled,
    /// Only the pidfd-verified leader was signalled; its descendants were not verified or signalled.
    SignaledLeaderOnly,
    NotRunning,
    /// The live host held this exact binding and dropped it; no process was signalled.
    Unbound,
}

/// What one reachability probe must prove: the account's configured route endpoint when it has one, else the
/// adapter's own base; `epoch` is the account's probe epoch read with the endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget {
    pub account_key: String,
    pub endpoint: Option<akort_daemon_kernel::state::AccountEndpoint>,
    pub epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReattachRefused {
    #[error("adapter has no reconnectable control channel")]
    NotReconnectable,
    #[error("live session does not match the resume attempt")]
    Mismatch,
    /// The host durably recorded the unbind of this exact binding; host listings never prove it.
    #[error("the resume attempt's binding was durably unbound")]
    Absent,
}

pub trait RuntimeAdapter: Send + Sync {
    fn adapter_key(&self) -> &'static str;

    fn runtime_class(&self) -> RuntimeClass;

    /// True when a launch seals `AKORT_AGENT_TOKEN` from `LaunchSpec::env` into containment; only then does the daemon mint and inject a bearer.
    fn seals_agent_bearer(&self) -> bool {
        true
    }

    /// Whether the launch path the next spawn would take enforces a lease scope; decided before the launch is
    /// authorized. Only [`LaunchContract::Contained`] launches join a scope.
    fn launch_contract(&self) -> LaunchContract {
        LaunchContract::Uncovered
    }

    /// Only multiplexed hosts expose a control channel a restarted daemon can reattach to.
    fn reconnectable(&self) -> bool {
        self.runtime_class() == RuntimeClass::Multiplexed
    }

    /// Whether [`Self::resume_tracking`] in a restarted daemon reports the turn's output again from its start, until the earlier daemon wrote and acknowledged it. Without that, output the earlier daemon still held is gone.
    fn replays_turn_output(&self) -> bool {
        false
    }

    /// Readies the runtime without creating a session; multiplexed adapters ensure their host and return its URI.
    fn prepare<'a>(
        &'a self,
        _key: &'a SessionKey,
        _spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async { Ok(Prepared::default()) })
    }

    /// Starts a new native session; the launch must pass [`SessionBinding::check`] and tag the host session with the bind token.
    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>>;

    /// Resumes `external_session_id` under `binding`, with the same launch contract as [`Self::spawn`].
    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>>;

    /// Proves against the live host that it runs a session tagged with exactly `binding`; never by PID.
    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>>;

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>>;

    /// `Ok` once the runtime accepts the turn; a retry with the same `intent_key` returns the same ack without replaying input.
    fn deliver_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move { Err(not_wired(self.adapter_key(), "deliver_turn")) })
    }

    /// Whether the runtime accepted `intent_key`, for outbox recovery of a delivery whose outcome was lost.
    fn reconcile_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        Box::pin(async move {
            TurnReconcile::Unknown(format!(
                "{}: reconcile_turn unsupported",
                self.adapter_key()
            ))
        })
    }

    /// Asks the runtime to stop `attempt`; the adapter still reports `on_turn_settled` for it.
    fn cancel_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move { Err(not_wired(self.adapter_key(), "cancel_turn")) })
    }

    /// Injects `text` into the running `attempt` without ending it; `Unsupported` unless the runtime can.
    fn steer_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _attempt: &'a TurnAttempt,
        _text: &'a str,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async { Err(PoolError::Unsupported("steer_turn")) })
    }

    /// Whether the agent behind `launch` can open the files in its attachments folder; the error is the reason, shown to the owner.
    fn attachments_readable(&self, _launch: &SessionLaunch) -> Result<(), String> {
        Err(format!(
            "{} cannot show that its agents can open attachments",
            self.adapter_key()
        ))
    }

    /// The account numbers `launch` was started under, from its durable record; `None` when it has none, and then the session must be relaunched before its next turn.
    fn launched_account(&self, _launch: &SessionLaunch) -> Option<AccountStamp> {
        None
    }

    /// Whether sessions carry account numbers in a durable record, so that a missing one means "relaunch".
    fn records_launched_account(&self) -> bool {
        false
    }

    /// Reachability of `target`; an adapter that cannot reach a configured endpoint answers `Unsupported`.
    fn probe<'a>(&'a self, _target: &'a ProbeTarget) -> Io<'a, ProbeOutcome> {
        Box::pin(async { ProbeOutcome::Unsupported })
    }

    /// The provider's own id for the accepted `attempt`, if the runtime has one.
    fn turn_identity<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        Box::pin(async { None })
    }

    /// Resumes observing the accepted `attempt` on a reattached session so it still settles.
    fn resume_tracking<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _attempt: &'a TurnAttempt,
        _provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async { Err(PoolError::Unsupported("resume_tracking")) })
    }

    /// Cancels the turn the provider knows as `provider_turn_id`, for a runtime that no longer holds `attempt` in memory.
    fn cancel_provider_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _attempt: &'a TurnAttempt,
        _provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        Box::pin(async { CancelOutcome::Unknown })
    }
}

/// An in-process session launch echoing `binding`.
#[doc(hidden)]
pub fn in_process_launch(external_session_id: String, binding: &SessionBinding) -> SessionLaunch {
    SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id,
        control_channel_uri: binding.control_channel_uri.clone(),
        session_bind_token: binding.session_bind_token.clone(),
        process_group_token: None,
    }
}
pub(crate) fn not_wired(adapter_key: &'static str, operation: &'static str) -> PoolError {
    PoolError::NotWired {
        adapter_key,
        operation,
    }
}

/// SIGTERMs the leader via a pidfd opened before the identity check; never a numeric PGID.
pub fn terminate_verified(
    host: &dyn ProcessHost,
    launch: &SessionLaunch,
) -> Result<TerminateOutcome, PoolError> {
    let (Some(pid), Some(start_identity)) = (launch.pid, launch.start_identity.as_deref()) else {
        return Err(PoolError::Unverified(
            "launch has no pid and start identity".into(),
        ));
    };
    signal_leader(host, pid, start_identity)
}

#[cfg(target_os = "linux")]
fn signal_leader(
    host: &dyn ProcessHost,
    pid: u32,
    start_identity: &str,
) -> Result<TerminateOutcome, PoolError> {
    use akort_daemon_containment::process::Liveness;
    use rustix::io::Errno;
    use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

    let typed_pid = i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| PoolError::Unverified(format!("invalid pid {pid}")))?;
    let pidfd = match pidfd_open(typed_pid, PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(Errno::SRCH) => return Ok(TerminateOutcome::NotRunning),
        Err(Errno::NOSYS) => return Err(PoolError::Unsupported("kernel lacks pidfd_open")),
        Err(err) => return Err(PoolError::Signal(format!("pidfd_open({pid}): {err}"))),
    };
    match host.inspect(pid, start_identity) {
        Liveness::Exited | Liveness::Reused => return Ok(TerminateOutcome::NotRunning),
        Liveness::Alive => {}
        Liveness::Unknown => {
            return Err(PoolError::Unverified(format!(
                "liveness of pid {pid} unknown"
            )));
        }
    }
    match pidfd_send_signal(&pidfd, Signal::TERM) {
        Ok(()) => Ok(TerminateOutcome::SignaledLeaderOnly),
        Err(Errno::SRCH) => Ok(TerminateOutcome::NotRunning),
        Err(err) => Err(PoolError::Signal(err.to_string())),
    }
}

#[cfg(not(target_os = "linux"))]
fn signal_leader(
    _host: &dyn ProcessHost,
    _pid: u32,
    _start_identity: &str,
) -> Result<TerminateOutcome, PoolError> {
    Err(PoolError::Unsupported(
        "race-free signalling needs Linux pidfds",
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmSession {
    pub adapter_key: String,
    pub launch: SessionLaunch,
    pub last_activity_ms: i64,
}

/// In-memory warm sessions keyed by the full account-scoped [`SessionKey`].
#[derive(Debug, Default)]
pub struct HarnessPool {
    sessions: Mutex<BTreeMap<SessionKey, WarmSession>>,
}

impl HarnessPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, key: SessionKey, session: WarmSession) -> Option<WarmSession> {
        self.sessions.lock().insert(key, session)
    }

    pub fn get(&self, key: &SessionKey) -> Option<WarmSession> {
        self.sessions.lock().get(key).cloned()
    }

    pub fn remove(&self, key: &SessionKey) -> Option<WarmSession> {
        self.sessions.lock().remove(key)
    }

    pub fn touch(&self, key: &SessionKey, now_ms: i64) -> bool {
        match self.sessions.lock().get_mut(key) {
            Some(session) => {
                session.last_activity_ms = now_ms;
                true
            }
            None => false,
        }
    }

    pub fn len(&self) -> usize {
        self.sessions.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.lock().is_empty()
    }

    /// Keys ordered least recently active first (ties broken by key).
    pub fn lru_keys(&self) -> Vec<SessionKey> {
        let sessions = self.sessions.lock();
        let mut keys: Vec<_> = sessions
            .iter()
            .map(|(key, session)| (session.last_activity_ms, key.clone()))
            .collect();
        keys.sort();
        keys.into_iter().map(|(_, key)| key).collect()
    }
}

#[cfg(test)]
#[path = "pool_tests.rs"]
mod tests;
