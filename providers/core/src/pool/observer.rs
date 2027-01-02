use akort_daemon_kernel::session::ProviderSignal;
use akort_daemon_kernel::usage::{CommandSample, UsageSample};

use super::*;

/// Turn events an adapter observes for the agent that owns a session; anything persisting turn output must buffer it per attempt until `commit_turn_accepted` commits.
pub trait TurnObserver: Send + Sync {
    fn on_usage<'a>(&'a self, agent_id: &'a str, sample: UsageSample) -> Io<'a, ()>;

    fn on_file_edit<'a>(&'a self, agent_id: &'a str, path: &'a str, changed_loc: u64)
    -> Io<'a, ()>;

    fn on_command<'a>(&'a self, agent_id: &'a str, sample: CommandSample) -> Io<'a, ()>;

    /// Usage reported while `attempt` ran; consumers that key usage by attempt override it, the rest keep [`Self::on_usage`].
    fn on_attempt_usage<'a>(
        &'a self,
        agent_id: &'a str,
        _attempt: &'a TurnAttempt,
        sample: UsageSample,
    ) -> Io<'a, ()> {
        self.on_usage(agent_id, sample)
    }

    /// The thread's cumulative token total counted through `attempt`, reported just before its usage; consumers that persist it do so with the attempt's settle.
    fn on_thread_watermark<'a>(
        &'a self,
        _agent_id: &'a str,
        _attempt: &'a TurnAttempt,
        _account_key: &'a str,
        _thread_id: &'a str,
        _total: u64,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    /// The total committed for `thread_id` under `account_key`; 0 when none was.
    fn thread_watermark<'a>(&'a self, _account_key: &'a str, _thread_id: &'a str) -> Io<'a, u64> {
        Box::pin(async { 0 })
    }

    /// The provider rejected or failed `attempt`; `signal` is its classified evidence.
    fn on_provider_error<'a>(
        &'a self,
        _agent_id: &'a str,
        _attempt: &'a TurnAttempt,
        _signal: ProviderSignal,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    /// Real quota window telemetry reported by a provider (e.g. Claude `rate_limit_info`), even on allowed turns.
    fn on_quota_telemetry<'a>(
        &'a self,
        _account_key: &'a str,
        _windows: Vec<QuotaWindowSample>,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    /// Streamed text of `attempt`; adapters forward only the attempt they accepted, and consumers gate persistence on it.
    fn on_text<'a>(
        &'a self,
        _agent_id: &'a str,
        _attempt: &'a TurnAttempt,
        _delta: &'a str,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    /// A tool call of `attempt`, under the same attempt gating as [`Self::on_text`].
    fn on_tool_call<'a>(
        &'a self,
        _agent_id: &'a str,
        _attempt: &'a TurnAttempt,
        _call: ToolCallEvent,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    /// The result of a tool call of `attempt`, under the same attempt gating as [`Self::on_text`].
    fn on_tool_result<'a>(
        &'a self,
        _agent_id: &'a str,
        _attempt: &'a TurnAttempt,
        _result: ToolResultEvent,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    /// Reported exactly once per accepted attempt, after its last `on_text` / `on_tool_call` / `on_tool_result`.
    fn on_turn_settled<'a>(
        &'a self,
        _agent_id: &'a str,
        _attempt: &'a TurnAttempt,
        _outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    /// Writes the agent's buffered output and settlements before its runtime forgets them; `false` while any of them is unwritten or failed to write. Another agent's output never counts.
    fn flush_durably<'a>(&'a self, _agent_id: &'a str) -> Io<'a, bool> {
        Box::pin(async { true })
    }

    /// Resolves once output that [`Self::flush_durably`] reported as unwritten is stored, or its loss is; never for output that was merely dropped. Cancel safe. An observer whose flush can answer `false` must implement it: this default then never resolves.
    fn written<'a>(&'a self, agent_id: &'a str) -> Io<'a, ()> {
        Box::pin(async move {
            if !self.flush_durably(agent_id).await {
                std::future::pending::<()>().await;
            }
        })
    }

    /// The agent's runtime can keep no more unwritten output. Records that a restart can no longer replay all of it; until this is `true` the runtime must not forget any.
    fn release_unwritten<'a>(&'a self, _agent_id: &'a str) -> Io<'a, bool> {
        Box::pin(async { true })
    }
}

/// A tool invocation the runtime made during a turn; `arguments_json` is the provider's raw JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallEvent {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

/// How the call with the same `id` as its [`ToolCallEvent`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResultEvent {
    pub id: String,
    pub succeeded: bool,
    pub output: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    /// The provider's or runtime's own words, for diagnostics only.
    Failed(String),
    /// The turn was handed over, but the program that should have read it never started.
    NotRun(NotRun),
    /// Akort ended the turn. The thread says why, also after words of the agent.
    Ended(Ended),
}

/// One user turn handed to a warm session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRequest {
    pub attempt: TurnAttempt,
    pub thread_id: String,
    pub text: String,
    /// Transcript the session never received, delivered ahead of `text`; from `session_store::pending_replay`.
    pub replay: Option<HandoffReplay>,
}

/// The runtime's acknowledgement that it now owns the turn; `runtime_ack_id` is stable and non-empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnAccepted {
    pub runtime_ack_id: String,
}
