//! Multiplexed harness session pool: runtime classes, adapters and warm sessions.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use akort_proto::v1::CapabilitySupport;
use parking_lot::Mutex;

use akort_proto::v1;

use super::ProviderSignal;
use super::adapters::Observed;
pub use super::adapters::{
    AcpConfig, AntigravityAcp, ClaudeCli, ClaudeConfig, CodexAppServer, CodexConfig, LocalOpenAiV1,
    LocalV1Config, OpenCodeConfig, OpenCodeServe,
};
use super::descriptor;
use crate::Io;
use crate::authz::CanonicalRole;
use crate::daemon::AkortDaemon;
use crate::mcp::advisories::{AdvisoryTracker, CommandSample, SampleSession, UsageSample};
use crate::process::{ProcessHost, ProcfsHost};
use crate::telemetry::{UsageCall, UsageCallSink};

pub const LOW_MEMORY_CAPABILITY: usize = 8;
pub const ENV_AGENT_ROLE: &str = "AKORT_AGENT_ROLE";

const CLAUDE_COMPETING_ORCHESTRATION_TOOLS: &[&str] = &[
    "Agent",
    "Task",
    "TaskCreate",
    "TaskUpdate",
    "TaskList",
    "TaskGet",
    "TaskOutput",
    "TaskStop",
    "TodoWrite",
    "EnterPlanMode",
    "ExitPlanMode",
    "EnterWorktree",
    "ExitWorktree",
    "CronCreate",
    "CronDelete",
    "CronList",
    "ScheduleWakeup",
    "RemoteTrigger",
    "SendMessage",
    "TeamCreate",
    "TeamDelete",
];
const CLAUDE_WRITE_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];
const OPENCODE_COMPETING_ORCHESTRATION_TOOLS: &[&str] = &["task", "todowrite", "todoread"];
const OPENCODE_WRITE_TOOLS: &[&str] = &["write", "edit", "patch"];

pub const fn role_is_read_only(role: CanonicalRole) -> bool {
    matches!(
        role,
        CanonicalRole::Researcher
            | CanonicalRole::Reviewer
            | CanonicalRole::SpecReviewer
            | CanonicalRole::Watcher
    )
}

pub fn claude_disallowed_tools(role: Option<CanonicalRole>) -> Vec<&'static str> {
    let mut tools = CLAUDE_COMPETING_ORCHESTRATION_TOOLS.to_vec();
    if role.is_some_and(role_is_read_only) {
        tools.extend_from_slice(CLAUDE_WRITE_TOOLS);
    }
    tools
}

pub fn claude_disallowed_tools_arg(role: Option<CanonicalRole>) -> String {
    claude_disallowed_tools(role).join(",")
}

pub fn opencode_disabled_tools(role: Option<CanonicalRole>) -> Vec<&'static str> {
    let mut tools = OPENCODE_COMPETING_ORCHESTRATION_TOOLS.to_vec();
    if role.is_some_and(role_is_read_only) {
        tools.extend_from_slice(OPENCODE_WRITE_TOOLS);
    }
    tools
}

pub fn codex_disabled_features(role: Option<CanonicalRole>) -> Vec<&'static str> {
    let mut features = vec!["features.multi_agent"];
    if role.is_some_and(role_is_read_only) {
        features.push("features.apply_patch_freeform");
    }
    features
}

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

    /// Reported exactly once per accepted attempt, after its last `on_text` / `on_tool_call`.
    fn on_turn_settled<'a>(
        &'a self,
        _agent_id: &'a str,
        _attempt: &'a TurnAttempt,
        _outcome: TurnOutcome,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    /// Drains any buffered turn output and settlements durably before acknowledging upstream state; returns `false` if any write failed.
    fn flush_durably<'a>(&'a self) -> Io<'a, bool> {
        Box::pin(async { true })
    }
}

/// One real provider-reported quota window sample (e.g. `five_hour` or `seven_day`).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaWindowSample {
    pub window_key: String,
    pub used_fraction: f64,
    pub resets_at: Option<chrono::DateTime<chrono::Utc>>,
    pub measured_at: chrono::DateTime<chrono::Utc>,
}

/// A tool invocation the runtime made during a turn; `arguments_json` is the provider's raw JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallEvent {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    Failed(String),
}

/// The generation-fenced identity of one delivery: the outbox `intent_key` and the agent turn it was issued for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TurnAttempt {
    pub intent_key: String,
    pub turn_id: String,
    pub turn_generation: u64,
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

/// Committed transcript `covered_from..=covered_to` a replacement session has not received, resolved from its handoff packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffReplay {
    pub packet_id: String,
    pub covered_from: i64,
    pub covered_to: i64,
    pub summary: Option<String>,
    pub messages: Vec<ReplayMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayMessage {
    pub ordinal: i64,
    pub role: ReplayRole,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayRole {
    Owner,
    Coordinator,
    Agent,
    System,
}

impl ReplayRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Coordinator => "coordinator",
            Self::Agent => "agent",
            Self::System => "system",
        }
    }
}

impl std::fmt::Display for ReplayRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The runtime's acknowledgement that it now owns the turn; `runtime_ack_id` is stable and non-empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnAccepted {
    pub runtime_ack_id: String,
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

/// Forwards adapter turn events to the gateway's advisory tracker and delivers the advisories it fires.
pub struct AdvisoryBridge {
    daemon: Arc<AkortDaemon>,
    tracker: Arc<AdvisoryTracker>,
}

impl AdvisoryBridge {
    pub fn new(daemon: Arc<AkortDaemon>, tracker: Arc<AdvisoryTracker>) -> Self {
        Self { daemon, tracker }
    }

    fn role_of(&self, agent_id: &str) -> Option<CanonicalRole> {
        self.daemon.read(|state| {
            let agent = state.get::<v1::Agent>(agent_id)?;
            CanonicalRole::parse(&agent.role_key)
        })
    }
}

impl TurnObserver for AdvisoryBridge {
    fn on_usage<'a>(&'a self, agent_id: &'a str, sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async move {
            let Some(role) = self.role_of(agent_id) else {
                return;
            };
            for trigger in self.tracker.record_usage(agent_id, role, sample) {
                if let Err(err) = self.tracker.deliver(&self.daemon, &trigger).await {
                    tracing::warn!(agent_id, %err, "advisory delivery failed");
                }
            }
        })
    }

    fn on_file_edit<'a>(
        &'a self,
        agent_id: &'a str,
        path: &'a str,
        changed_loc: u64,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            if let Some(role) = self.role_of(agent_id) {
                self.tracker
                    .record_file_edit(agent_id, role, path, changed_loc);
            }
        })
    }

    fn on_command<'a>(&'a self, agent_id: &'a str, sample: CommandSample) -> Io<'a, ()> {
        Box::pin(async move {
            if let Some(role) = self.role_of(agent_id) {
                self.tracker.record_command(agent_id, role, &sample);
            }
        })
    }
}

/// Records one `usage_calls` row per runtime-reported call (hook H1); the write is queued, never awaited.
pub struct UsageRecorder {
    daemon: Arc<AkortDaemon>,
    sink: Arc<dyn UsageCallSink>,
}

impl UsageRecorder {
    pub fn new(daemon: Arc<AkortDaemon>, sink: Arc<dyn UsageCallSink>) -> Self {
        Self { daemon, sink }
    }

    fn usage_call(&self, agent_id: &str, sample: &UsageSample) -> Option<UsageCall> {
        self.daemon.read(|state| {
            crate::telemetry::usage_call_for(state, agent_id, sample, chrono::Utc::now())
        })
    }
}

/// Hex sha256 over the agent, the producing session and its call key, each length-prefixed so a repeat report of one call keeps one id.
pub fn usage_event_id(agent_id: &str, session: &SampleSession, call_key: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let session_gen = session.session_gen.to_string();
    for field in [
        agent_id,
        &session.harness_key,
        &session.provider_key,
        &session.account_key,
        &session_gen,
        call_key,
    ] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    format!("usage:{}", hex::encode(hasher.finalize()))
}

impl TurnObserver for UsageRecorder {
    fn on_usage<'a>(&'a self, agent_id: &'a str, sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async move {
            if let Some(call) = self.usage_call(agent_id, &sample) {
                self.sink.record_usage_call(&call);
            }
        })
    }

    // The turn ledger owns attempt-keyed usage: written in the settle tx, or kept in the SettleFailed hold.
    fn on_attempt_usage<'a>(
        &'a self,
        _agent_id: &'a str,
        _attempt: &'a TurnAttempt,
        _sample: UsageSample,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_quota_telemetry<'a>(
        &'a self,
        account_key: &'a str,
        windows: Vec<QuotaWindowSample>,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            crate::routing::accounts::record_quota_windows(&self.daemon, account_key, windows)
                .await;
        })
    }

    fn on_file_edit<'a>(
        &'a self,
        _agent_id: &'a str,
        _path: &'a str,
        _changed_loc: u64,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _agent_id: &'a str, _sample: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }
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

/// What a launch can promise about its process tree and the lease scope it was authorized against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchContract {
    /// Each spawn is a bubblewrap-contained tree started by the join launcher: the whole tree stays in the scope.
    Contained,
    /// Shared, in-process, remote or uncontained: the tree may live or move outside any scope.
    Uncovered,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct LaunchSpec {
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub env: BTreeMap<String, String>,
    /// The lease scope a contained launch joins before bubblewrap forks; its outcome is the join acknowledgement.
    pub scope_join: Option<crate::containment::ScopeJoin>,
}

impl LaunchSpec {
    pub fn role(&self) -> Option<CanonicalRole> {
        self.env
            .get(ENV_AGENT_ROLE)
            .and_then(|value| CanonicalRole::parse(value.trim()))
    }

    pub fn with_role(mut self, role: CanonicalRole) -> Self {
        self.env
            .insert(ENV_AGENT_ROLE.to_owned(), role.as_str().to_owned());
        self
    }
}

impl std::fmt::Debug for LaunchSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchSpec")
            .field("cwd", &self.cwd)
            .field("model", &self.model)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("scope_join", &self.scope_join)
            .finish()
    }
}

/// `text` with every agent or bridge bearer replaced by `[redacted]`, for any sink that may carry child output.
pub fn redact_bearers(text: &str) -> std::borrow::Cow<'_, str> {
    let mut spans = bearer_spans(text).peekable();
    if spans.peek().is_none() {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for span in spans {
        out.push_str(&text[copied..span.start]);
        out.push_str("[redacted]");
        copied = span.end;
    }
    out.push_str(&text[copied..]);
    std::borrow::Cow::Owned(out)
}

/// Whether `c` can continue an agent or bridge bearer; both prefixes are made only of such chars.
pub fn is_bearer_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == ':'
}

/// Byte ranges of every agent or bridge bearer in `text`, prefix included, in order and non-overlapping.
pub fn bearer_spans(text: &str) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    let prefixes = [
        crate::authz::AGENT_TOKEN_PREFIX,
        crate::authz::BRIDGE_TOKEN_PREFIX,
    ];
    let mut from = 0;
    // Next match per prefix; `None` once a prefix is exhausted, so each prefix is scanned once overall.
    let mut next = prefixes.map(|prefix| text.find(prefix));
    std::iter::from_fn(move || {
        for (slot, prefix) in next.iter_mut().zip(prefixes) {
            if let Some(at) = *slot
                && at < from
            {
                *slot = text[from..].find(prefix).map(|found| from + found);
            }
        }
        let (start, prefix_len) = next
            .iter()
            .zip(prefixes)
            .filter_map(|(at, prefix)| at.map(|at| (at, prefix.len())))
            .min_by_key(|(at, _)| *at)?;
        let token = start + prefix_len;
        let end = text[token..]
            .find(|c: char| !is_bearer_char(c))
            .map_or(text.len(), |end| token + end);
        from = end;
        Some(start..end)
    })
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
    /// The error a refusal wraps, or this error itself.
    pub fn unrefused(&self) -> &PoolError {
        match self {
            Self::Refused { error, .. } => error.unrefused(),
            other => other,
        }
    }
}

/// What one reachability probe must prove: the account's configured route endpoint when it has one, else the
/// adapter's own base; `epoch` is the account's probe epoch read with the endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget {
    pub account_key: String,
    pub endpoint: Option<crate::state::AccountEndpoint>,
    pub epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReattachRefused {
    #[error("adapter has no reconnectable control channel")]
    NotReconnectable,
    #[error("{0}: reattach is not wired yet")]
    NotWired(&'static str),
    #[error("live session does not match the resume attempt")]
    Mismatch,
    /// The host durably recorded the unbind of this exact binding; host listings never prove it.
    #[error("the resume attempt's binding was durably unbound")]
    Absent,
}

/// Harnesses whose adapter seals the launch bearer into the contained worker; a session of one outlives no pin generation.
pub fn harness_seals_agent_bearer(harness_key: &str) -> bool {
    matches!(
        harness_key,
        "claude" | "codex" | "opencode" | "antigravity" | "acp" | "local-v1"
    )
}

pub trait RuntimeAdapter: Send + Sync {
    fn adapter_key(&self) -> &'static str;

    fn runtime_class(&self) -> RuntimeClass;

    /// True when a launch seals `AKORT_AGENT_TOKEN` from `LaunchSpec::env` into containment; only then does the daemon mint and inject a bearer.
    fn seals_agent_bearer(&self) -> bool {
        harness_seals_agent_bearer(self.adapter_key())
    }

    /// Whether the launch path the next spawn would take enforces a lease scope; decided before the launch is
    /// authorized. Only [`LaunchContract::Contained`] launches join a scope.
    fn launch_contract(&self) -> LaunchContract {
        LaunchContract::Uncovered
    }

    fn low_memory(&self) -> CapabilitySupport {
        descriptor(self.adapter_key()).capabilities[LOW_MEMORY_CAPABILITY]
    }

    /// Only multiplexed hosts expose a control channel a restarted daemon can reattach to.
    fn reconnectable(&self) -> bool {
        self.runtime_class() == RuntimeClass::Multiplexed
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
pub(crate) fn in_process_launch(
    external_session_id: String,
    binding: &SessionBinding,
) -> SessionLaunch {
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

pub fn process_group_token(pgid: u32) -> String {
    format!("pgid:{pgid}")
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
    use crate::process::Liveness;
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

pub struct AdapterRegistry {
    adapters: BTreeMap<&'static str, Arc<dyn RuntimeAdapter>>,
}

impl AdapterRegistry {
    pub fn empty() -> Self {
        Self {
            adapters: BTreeMap::new(),
        }
    }

    pub fn production(host: Arc<dyn ProcessHost>) -> Self {
        Self::production_with(host, None, AdapterConfigs::default())
    }

    /// `production` with `observer` attached to every adapter that reports turn events.
    pub fn production_observed(
        host: Arc<dyn ProcessHost>,
        observer: Arc<dyn TurnObserver>,
    ) -> Self {
        Self::production_with(host, Some(observer), AdapterConfigs::default())
    }

    /// Every production adapter on `configs`; one missing its required config stays registered and refuses launches.
    pub fn production_with(
        host: Arc<dyn ProcessHost>,
        observer: Option<Arc<dyn TurnObserver>>,
        configs: AdapterConfigs,
    ) -> Self {
        let observer = observer.as_ref();
        let AdapterConfigs {
            claude,
            codex,
            opencode,
            acp,
            local_v1,
        } = configs;
        Self::empty()
            .with(Arc::new(
                ClaudeCli::new(host.clone(), claude).observed(observer),
            ))
            .with(Arc::new(
                CodexAppServer::new(host.clone(), codex).observed(observer),
            ))
            .with(Arc::new(
                OpenCodeServe::new(host.clone(), opencode).observed(observer),
            ))
            .with(Arc::new(AntigravityAcp::new(host, acp).observed(observer)))
            .with(Arc::new(LocalOpenAiV1::new(local_v1).observed(observer)))
    }

    pub fn with(mut self, adapter: Arc<dyn RuntimeAdapter>) -> Self {
        self.adapters.insert(adapter.adapter_key(), adapter);
        self
    }

    pub fn get(&self, adapter_key: &str) -> Option<Arc<dyn RuntimeAdapter>> {
        self.adapters.get(adapter_key).cloned()
    }

    pub fn adapter_keys(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.adapters.keys().copied()
    }
}

/// Production adapter backed by `/proc` identity; `None` for adapters without a runtime (e.g. `acp`).
pub fn adapter_for(adapter_key: &str) -> Option<Arc<dyn RuntimeAdapter>> {
    static REGISTRY: OnceLock<AdapterRegistry> = OnceLock::new();
    REGISTRY
        .get_or_init(|| AdapterRegistry::production(Arc::new(ProcfsHost)))
        .get(adapter_key)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmSession {
    pub adapter_key: String,
    pub launch: SessionLaunch,
    pub last_activity_ms: i64,
}

/// Launch settings for each production adapter; `Default` has no daemon paths, so Claude and Antigravity refuse to launch.
#[derive(Debug, Clone, Default)]
pub struct AdapterConfigs {
    pub claude: ClaudeConfig,
    pub codex: CodexConfig,
    pub opencode: OpenCodeConfig,
    pub acp: AcpConfig,
    pub local_v1: LocalV1Config,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeCall {
    Spawn(SessionKey),
    Resume {
        key: SessionKey,
        external_session_id: String,
        binding: SessionBinding,
    },
    Reattach {
        key: SessionKey,
        binding: SessionBinding,
    },
    Terminate(String),
    /// A delivery the runtime accepted for the first time; same-intent retries are not recorded.
    DeliverTurn(TurnAttempt),
    CancelTurn(TurnAttempt),
    SteerTurn {
        attempt: TurnAttempt,
        text: String,
    },
    Probe(ProbeTarget),
    ResumeTracking {
        attempt: TurnAttempt,
        provider_turn_id: Option<String>,
    },
    CancelProviderTurn {
        attempt: TurnAttempt,
        provider_turn_id: String,
    },
}

struct FakeSession {
    key: SessionKey,
    binding: SessionBinding,
    launch: SessionLaunch,
}

struct FakeState {
    calls: Vec<FakeCall>,
    specs: Vec<(SessionKey, LaunchSpec)>,
    live: BTreeMap<String, FakeSession>,
    next_id: u32,
    prepares: usize,
    prepare_failure: Option<PoolError>,
    launch_failure: Option<PoolError>,
    reattach: Option<Result<Reattached, ReattachRefused>>,
    accepted: BTreeMap<String, TurnAccepted>,
    delivered: Vec<TurnRequest>,
    steer: Option<Result<(), PoolError>>,
    probe: Option<ProbeOutcome>,
    identity: Option<Option<String>>,
    resume_tracking: Option<Result<(), PoolError>>,
    cancel_provider: Option<CancelOutcome>,
}

/// Scriptable adapter for tests: records calls, counts live native sessions and dedupes turns by `intent_key`.
pub struct FakeAdapter {
    adapter_key: &'static str,
    class: RuntimeClass,
    state: Mutex<FakeState>,
    observer: Option<Arc<dyn TurnObserver>>,
}

impl FakeAdapter {
    pub fn new(adapter_key: &'static str, class: RuntimeClass) -> Self {
        Self {
            adapter_key,
            class,
            state: Mutex::new(FakeState {
                calls: Vec::new(),
                specs: Vec::new(),
                live: BTreeMap::new(),
                next_id: 1,
                prepares: 0,
                prepare_failure: None,
                launch_failure: None,
                reattach: None,
                accepted: BTreeMap::new(),
                delivered: Vec::new(),
                steer: None,
                probe: None,
                identity: None,
                resume_tracking: None,
                cancel_provider: None,
            }),
            observer: None,
        }
    }

    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Reports usage for `key`'s agent through the observer; a no-op without one.
    pub async fn emit_usage(&self, key: &SessionKey, sample: UsageSample) {
        if let Some(observer) = &self.observer {
            observer.on_usage(&key.agent_id, sample).await;
        }
    }

    /// Reports attempt-keyed usage for `key`'s agent through the observer; a no-op without one.
    pub async fn emit_attempt_usage(
        &self,
        key: &SessionKey,
        attempt: &TurnAttempt,
        sample: UsageSample,
    ) {
        if let Some(observer) = &self.observer {
            observer
                .on_attempt_usage(&key.agent_id, attempt, sample)
                .await;
        }
    }

    pub async fn emit_provider_error(
        &self,
        key: &SessionKey,
        attempt: &TurnAttempt,
        signal: ProviderSignal,
    ) {
        if let Some(observer) = &self.observer {
            observer
                .on_provider_error(&key.agent_id, attempt, signal)
                .await;
        }
    }

    /// Reports quota window telemetry for `key`'s account through the observer; a no-op without one.
    pub async fn emit_quota_telemetry(&self, key: &SessionKey, windows: Vec<QuotaWindowSample>) {
        if let Some(observer) = &self.observer {
            observer.on_quota_telemetry(&key.account_key, windows).await;
        }
    }

    pub async fn emit_file_edit(&self, key: &SessionKey, path: &str, changed_loc: u64) {
        if let Some(observer) = &self.observer {
            observer
                .on_file_edit(&key.agent_id, path, changed_loc)
                .await;
        }
    }

    pub async fn emit_command(&self, key: &SessionKey, sample: CommandSample) {
        if let Some(observer) = &self.observer {
            observer.on_command(&key.agent_id, sample).await;
        }
    }

    /// The next `prepare` fails with `error`.
    pub fn fail_next_prepare(&self, error: PoolError) {
        self.state.lock().prepare_failure = Some(error);
    }

    /// The next `spawn` or `resume` fails with `error` without creating a session.
    pub fn fail_next_launch(&self, error: PoolError) {
        self.state.lock().launch_failure = Some(error);
    }

    /// Overrides `reattach`; unscripted, a multiplexed fake verifies the binding against its own live sessions.
    pub fn script_reattach(&self, outcome: Result<Reattached, ReattachRefused>) {
        self.state.lock().reattach = Some(outcome);
    }

    /// Every `steer_turn` returns `outcome`; unscripted, it is `Unsupported`.
    pub fn script_steer(&self, outcome: Result<(), PoolError>) {
        self.state.lock().steer = Some(outcome);
    }

    /// Every `probe` returns `outcome`; unscripted, it is `Unsupported`.
    pub fn script_probe(&self, outcome: ProbeOutcome) {
        self.state.lock().probe = Some(outcome);
    }

    /// Every `turn_identity` returns `identity`; unscripted, it is `None`.
    pub fn script_turn_identity(&self, identity: Option<String>) {
        self.state.lock().identity = Some(identity);
    }

    /// Every `resume_tracking` returns `outcome`; unscripted, it is `Unsupported`.
    pub fn script_resume_tracking(&self, outcome: Result<(), PoolError>) {
        self.state.lock().resume_tracking = Some(outcome);
    }

    /// Every `cancel_provider_turn` returns `outcome`; unscripted, it is `Unknown`.
    pub fn script_cancel_provider_turn(&self, outcome: CancelOutcome) {
        self.state.lock().cancel_provider = Some(outcome);
    }

    pub fn calls(&self) -> Vec<FakeCall> {
        self.state.lock().calls.clone()
    }

    pub fn prepares(&self) -> usize {
        self.state.lock().prepares
    }

    /// Every `LaunchSpec` passed to `spawn` or `resume`, in order.
    pub fn launch_specs(&self) -> Vec<(SessionKey, LaunchSpec)> {
        self.state.lock().specs.clone()
    }

    /// Each turn the runtime accepted, once per `intent_key`.
    pub fn delivered_turns(&self) -> Vec<TurnRequest> {
        self.state.lock().delivered.clone()
    }

    pub fn live_sessions(&self, key: &SessionKey) -> usize {
        self.state
            .lock()
            .live
            .values()
            .filter(|session| session.key == *key)
            .count()
    }

    pub fn total_live_sessions(&self) -> usize {
        self.state.lock().live.len()
    }

    fn host_uri(&self, key: &SessionKey) -> String {
        format!("fake://{}/{}", self.adapter_key, key.account_key)
    }

    fn launch(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        external_session_id: Option<&str>,
        binding: &SessionBinding,
    ) -> Result<SessionLaunch, PoolError> {
        let mut state = self.state.lock();
        state.specs.push((key.clone(), spec.clone()));
        if let Some(error) = state.launch_failure.take() {
            return Err(error);
        }
        let n = state.next_id;
        state.next_id += 1;
        let external_session_id =
            external_session_id.map_or_else(|| format!("fake-session-{n}"), str::to_owned);
        let pid = 100_000 + n;
        let subprocess = self.class == RuntimeClass::PerSessionSubprocess;
        let launch = SessionLaunch {
            pid: subprocess.then_some(pid),
            start_identity: subprocess.then(|| fake_start_identity(n)),
            external_session_id: external_session_id.clone(),
            control_channel_uri: binding.control_channel_uri.clone(),
            session_bind_token: binding.session_bind_token.clone(),
            process_group_token: subprocess.then(|| process_group_token(pid)),
        };
        state.live.insert(
            external_session_id,
            FakeSession {
                key: key.clone(),
                binding: binding.clone(),
                launch: launch.clone(),
            },
        );
        Ok(launch)
    }

    fn verify_binding(
        &self,
        state: &FakeState,
        key: &SessionKey,
        binding: &SessionBinding,
    ) -> Result<Reattached, ReattachRefused> {
        if !self.reconnectable() || binding.control_channel_uri.is_none() {
            return Err(ReattachRefused::NotReconnectable);
        }
        state
            .live
            .values()
            .find(|session| session.key == *key && session.binding == *binding)
            .map(|session| Reattached {
                launch: session.launch.clone(),
                session_gen: session.binding.session_gen,
            })
            .ok_or(ReattachRefused::Mismatch)
    }
}

/// A current-boot procfs identity for a pid no real process holds, so `ProcfsHost` proves it exited.
fn fake_start_identity(n: u32) -> String {
    let boot = ProcfsHost::boot_id().unwrap_or_else(|| "fake-boot".into());
    format!("procfs:{boot}:fake-{n}")
}

impl RuntimeAdapter for FakeAdapter {
    fn adapter_key(&self) -> &'static str {
        self.adapter_key
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.class
    }

    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        _spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.prepares += 1;
            if let Some(error) = state.prepare_failure.take() {
                return Err(error);
            }
            Ok(Prepared {
                control_channel_uri: (self.class == RuntimeClass::Multiplexed)
                    .then(|| self.host_uri(key)),
            })
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.state.lock().calls.push(FakeCall::Spawn(key.clone()));
            self.launch(key, spec, None, binding)
        })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.state.lock().calls.push(FakeCall::Resume {
                key: key.clone(),
                external_session_id: external_session_id.to_owned(),
                binding: binding.clone(),
            });
            self.launch(key, spec, Some(external_session_id), binding)
        })
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.calls.push(FakeCall::Reattach {
                key: key.clone(),
                binding: binding.clone(),
            });
            if !self.reconnectable() {
                return Err(ReattachRefused::NotReconnectable);
            }
            match state.reattach.clone() {
                Some(scripted) => scripted,
                None => self.verify_binding(&state, key, binding),
            }
        })
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state
                .calls
                .push(FakeCall::Terminate(launch.external_session_id.clone()));
            Ok(match state.live.remove(&launch.external_session_id) {
                Some(_) if self.class == RuntimeClass::Multiplexed => TerminateOutcome::Unbound,
                Some(_) => TerminateOutcome::Signaled,
                None => TerminateOutcome::NotRunning,
            })
        })
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            if let Some(accepted) = state.accepted.get(&turn.attempt.intent_key) {
                return Ok(accepted.clone());
            }
            if !state.live.contains_key(&launch.external_session_id) {
                return Err(PoolError::Launch(format!(
                    "session {} is not live",
                    launch.external_session_id
                )));
            }
            let accepted = TurnAccepted {
                runtime_ack_id: format!("fake-ack-{}", state.accepted.len() + 1),
            };
            state
                .accepted
                .insert(turn.attempt.intent_key.clone(), accepted.clone());
            state.delivered.push(turn.clone());
            state
                .calls
                .push(FakeCall::DeliverTurn(turn.attempt.clone()));
            Ok(accepted)
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        Box::pin(async move {
            match self.state.lock().accepted.get(intent_key) {
                Some(accepted) => TurnReconcile::Accepted(accepted.clone()),
                None => TurnReconcile::NotExecuted,
            }
        })
    }

    fn cancel_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            self.state
                .lock()
                .calls
                .push(FakeCall::CancelTurn(attempt.clone()));
            Ok(())
        })
    }

    fn steer_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        text: &'a str,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.calls.push(FakeCall::SteerTurn {
                attempt: attempt.clone(),
                text: text.to_owned(),
            });
            state
                .steer
                .clone()
                .unwrap_or(Err(PoolError::Unsupported("steer_turn")))
        })
    }

    fn probe<'a>(&'a self, target: &'a ProbeTarget) -> Io<'a, ProbeOutcome> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.calls.push(FakeCall::Probe(target.clone()));
            state.probe.unwrap_or(ProbeOutcome::Unsupported)
        })
    }

    fn turn_identity<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        _attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        Box::pin(async move { self.state.lock().identity.clone().flatten() })
    }

    fn resume_tracking<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.calls.push(FakeCall::ResumeTracking {
                attempt: attempt.clone(),
                provider_turn_id: provider_turn_id.map(str::to_owned),
            });
            state
                .resume_tracking
                .clone()
                .unwrap_or(Err(PoolError::Unsupported("resume_tracking")))
        })
    }

    fn cancel_provider_turn<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        Box::pin(async move {
            let mut state = self.state.lock();
            state.calls.push(FakeCall::CancelProviderTurn {
                attempt: attempt.clone(),
                provider_turn_id: provider_turn_id.to_owned(),
            });
            state.cancel_provider.unwrap_or(CancelOutcome::Unknown)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::CAPABILITY_KEYS;
    use CapabilitySupport::{Supported, Unavailable};

    const BEARER: &str = "akort-agent:0198b1c0-7c2e-7a40-9d11-2a3b4c5d6e7f:00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
    const BRIDGE: &str = "akort-bridge:0198b1c0-8d3f-7b51-ae22-3b4c5d6e7f80:ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";

    #[test]
    fn launch_spec_debug_never_prints_env_values() {
        let spec = LaunchSpec {
            env: BTreeMap::from([(
                crate::containment::ENV_AGENT_TOKEN.to_owned(),
                BEARER.into(),
            )]),
            ..LaunchSpec::default()
        };
        let debug = format!("{spec:?}");
        assert!(debug.contains("AKORT_AGENT_TOKEN"), "{debug}");
        assert!(
            !debug.contains(BEARER) && !debug.contains("akort-agent"),
            "{debug}"
        );
    }

    #[test]
    fn redact_bearers_masks_every_token_in_child_output() {
        let line = format!("auth failed for {BEARER}; retry {BEARER}. done");
        assert_eq!(
            redact_bearers(&line),
            "auth failed for [redacted]; retry [redacted]. done"
        );
        assert_eq!(redact_bearers("plain output"), "plain output");
        assert!(!redact_bearers(&format!("{{\"token\":\"{BEARER}\"}}")).contains("0198b1c0"));
    }

    #[test]
    fn redact_bearers_masks_agent_and_bridge_tokens_in_any_order() {
        for line in [
            format!("bridge {BRIDGE} end"),
            format!("agent {BEARER} end"),
            format!("mixed {BRIDGE} then {BEARER} end"),
            format!("mixed {BEARER} then {BRIDGE} end"),
        ] {
            let redacted = redact_bearers(&line);
            assert!(
                !redacted.contains("0198b1c0")
                    && !redacted.contains("ffeeddcc")
                    && !redacted.contains("akort-agent:")
                    && !redacted.contains("akort-bridge:"),
                "{line}: {redacted}"
            );
        }
        assert_eq!(
            redact_bearers(&format!("mixed {BRIDGE} then {BEARER} end")),
            "mixed [redacted] then [redacted] end"
        );
        assert_eq!(
            redact_bearers(&format!("mixed {BEARER} then {BRIDGE} end")),
            "mixed [redacted] then [redacted] end"
        );
        let spans: Vec<_> = bearer_spans(&format!("{BRIDGE} x {BEARER}"))
            .map(|span| span.len())
            .collect();
        assert_eq!(spans, [BRIDGE.len(), BEARER.len()]);
    }

    #[test]
    fn bearer_spans_scan_many_single_prefix_tokens_linearly() {
        const COUNT: usize = 20_000;
        let line = format!("{BEARER} ").repeat(COUNT);
        let started = std::time::Instant::now();
        let spans: Vec<_> = bearer_spans(&line).collect();
        let elapsed = started.elapsed();
        assert_eq!(spans.len(), COUNT);
        let stride = BEARER.len() + 1;
        for (index, span) in spans.iter().enumerate() {
            assert_eq!(*span, index * stride..index * stride + BEARER.len());
        }
        // Rescanning the absent bridge prefix per token is quadratic (seconds at this size).
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "{elapsed:?}"
        );
        let mixed = format!("{BRIDGE} {BEARER} {BRIDGE} ").repeat(3);
        let lens: Vec<_> = bearer_spans(&mixed).map(|span| span.len()).collect();
        assert_eq!(lens, [BRIDGE.len(), BEARER.len(), BRIDGE.len()].repeat(3));
        let ordered: Vec<_> = bearer_spans(&mixed).collect();
        assert!(ordered.windows(2).all(|w| w[0].end < w[1].start));
    }

    fn key(account: &str) -> SessionKey {
        SessionKey {
            agent_id: "agent-1".into(),
            harness_key: "h".into(),
            provider_key: "anthropic".into(),
            account_key: account.into(),
        }
    }

    fn bare_binding() -> SessionBinding {
        SessionBinding::fresh(Prepared::default())
    }

    fn warm(id: &str, at: i64) -> WarmSession {
        WarmSession {
            adapter_key: "claude".into(),
            launch: in_process_launch(id.into(), &bare_binding()),
            last_activity_ms: at,
        }
    }

    fn attempt(intent_key: &str, turn_generation: u64) -> TurnAttempt {
        TurnAttempt {
            intent_key: intent_key.into(),
            turn_id: format!("turn-{turn_generation}"),
            turn_generation,
        }
    }

    fn turn(intent_key: &str, turn_generation: u64) -> TurnRequest {
        TurnRequest {
            attempt: attempt(intent_key, turn_generation),
            thread_id: "t".into(),
            text: "hi".into(),
            replay: None,
        }
    }

    /// Implements only the required methods, so every defaulted turn method is exercised as shipped.
    struct Bare;

    impl RuntimeAdapter for Bare {
        fn adapter_key(&self) -> &'static str {
            "bare"
        }

        fn runtime_class(&self) -> RuntimeClass {
            RuntimeClass::InProcess
        }

        fn spawn<'a>(
            &'a self,
            _key: &'a SessionKey,
            _spec: &'a LaunchSpec,
            _binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            Box::pin(async { Err(not_wired("bare", "spawn")) })
        }

        fn resume<'a>(
            &'a self,
            _key: &'a SessionKey,
            _spec: &'a LaunchSpec,
            _external_session_id: &'a str,
            _binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            Box::pin(async { Err(not_wired("bare", "resume")) })
        }

        fn reattach<'a>(
            &'a self,
            _key: &'a SessionKey,
            _binding: &'a SessionBinding,
        ) -> Io<'a, Result<Reattached, ReattachRefused>> {
            Box::pin(async { Err(ReattachRefused::NotReconnectable) })
        }

        fn terminate<'a>(
            &'a self,
            _launch: &'a SessionLaunch,
        ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
            Box::pin(async { Ok(TerminateOutcome::NotRunning) })
        }
    }

    #[test]
    fn low_memory_index_names_low_memory() {
        assert_eq!(CAPABILITY_KEYS[LOW_MEMORY_CAPABILITY], "low_memory");
    }

    #[test]
    fn adapters_match_runtime_class_table() {
        let expected = [
            (
                "claude",
                RuntimeClass::PerSessionSubprocess,
                Unavailable,
                false,
            ),
            ("codex", RuntimeClass::Multiplexed, Supported, true),
            ("opencode", RuntimeClass::Multiplexed, Supported, true),
            ("antigravity", RuntimeClass::Multiplexed, Supported, true),
            ("local-v1", RuntimeClass::InProcess, Supported, false),
        ];
        let registry = AdapterRegistry::production(Arc::new(ProcfsHost));
        assert_eq!(registry.adapter_keys().count(), expected.len());
        for (adapter_key, class, low_memory, reconnectable) in expected {
            let adapter = adapter_for(adapter_key).unwrap();
            assert_eq!(adapter.adapter_key(), adapter_key);
            assert_eq!(adapter.runtime_class(), class, "{adapter_key}");
            assert_eq!(adapter.low_memory(), low_memory, "{adapter_key}");
            assert_eq!(
                adapter.low_memory(),
                descriptor(adapter_key).capabilities[LOW_MEMORY_CAPABILITY]
            );
            assert_eq!(adapter.reconnectable(), reconnectable, "{adapter_key}");
        }
        assert!(adapter_for("acp").is_none());
    }

    #[tokio::test]
    async fn non_reconnectable_adapters_refuse_reattach() {
        let binding = SessionBinding {
            control_channel_uri: Some("uri".into()),
            ..bare_binding()
        };
        for adapter_key in ["claude", "local-v1"] {
            let refused = adapter_for(adapter_key)
                .unwrap()
                .reattach(&key("a"), &binding)
                .await;
            assert_eq!(refused, Err(ReattachRefused::NotReconnectable));
        }
    }

    #[tokio::test]
    async fn default_turn_methods_are_not_wired_and_reconcile_unknown() {
        let launch = in_process_launch("s".into(), &bare_binding());
        assert_eq!(
            Bare.deliver_turn(&launch, &turn("i", 1)).await,
            Err(not_wired("bare", "deliver_turn"))
        );
        assert_eq!(
            Bare.cancel_turn(&launch, &attempt("i", 1)).await,
            Err(not_wired("bare", "cancel_turn"))
        );
        assert!(matches!(
            Bare.reconcile_turn(&launch, "i").await,
            TurnReconcile::Unknown(_)
        ));
        assert_eq!(
            Bare.prepare(&key("a"), &LaunchSpec::default()).await,
            Ok(Prepared::default())
        );
    }

    #[tokio::test]
    async fn seam_methods_default_to_unsupported_unknown_and_none() {
        let launch = in_process_launch("s".into(), &bare_binding());
        let at = attempt("i", 1);
        assert_eq!(
            Bare.steer_turn(&launch, &at, "x").await,
            Err(PoolError::Unsupported("steer_turn"))
        );
        assert_eq!(
            Bare.probe(&ProbeTarget {
                account_key: "a".into(),
                endpoint: None,
                epoch: 0
            })
            .await,
            ProbeOutcome::Unsupported
        );
        assert_eq!(Bare.turn_identity(&launch, &at).await, None);
        assert_eq!(
            Bare.resume_tracking(&launch, &at, Some("p")).await,
            Err(PoolError::Unsupported("resume_tracking"))
        );
        assert_eq!(
            Bare.cancel_provider_turn(&launch, &at, "p").await,
            CancelOutcome::Unknown
        );
    }

    #[tokio::test]
    async fn fake_scripts_seam_outcomes_and_records_calls() {
        let fake = FakeAdapter::new("codex", RuntimeClass::Multiplexed);
        let launch = in_process_launch("s".into(), &bare_binding());
        let at = attempt("i", 1);
        assert_eq!(
            fake.probe(&ProbeTarget {
                account_key: "a".into(),
                endpoint: None,
                epoch: 0
            })
            .await,
            ProbeOutcome::Unsupported
        );
        assert_eq!(fake.turn_identity(&launch, &at).await, None);
        fake.script_probe(ProbeOutcome::Reachable);
        fake.script_steer(Ok(()));
        fake.script_turn_identity(Some("provider-turn".into()));
        fake.script_resume_tracking(Ok(()));
        fake.script_cancel_provider_turn(CancelOutcome::AlreadyTerminal);
        assert_eq!(
            fake.probe(&ProbeTarget {
                account_key: "a".into(),
                endpoint: None,
                epoch: 0
            })
            .await,
            ProbeOutcome::Reachable
        );
        assert_eq!(fake.steer_turn(&launch, &at, "x").await, Ok(()));
        assert_eq!(
            fake.turn_identity(&launch, &at).await.as_deref(),
            Some("provider-turn")
        );
        assert_eq!(fake.resume_tracking(&launch, &at, None).await, Ok(()));
        assert_eq!(
            fake.cancel_provider_turn(&launch, &at, "provider-turn")
                .await,
            CancelOutcome::AlreadyTerminal
        );
        assert_eq!(
            fake.calls().last(),
            Some(&FakeCall::CancelProviderTurn {
                attempt: at,
                provider_turn_id: "provider-turn".into()
            })
        );
        fake.script_reattach(Err(ReattachRefused::Absent));
        let refused = fake.reattach(&key("a"), &bare_binding()).await;
        assert_eq!(refused, Err(ReattachRefused::Absent));
    }

    #[test]
    fn binding_check_requires_echo_and_no_process_on_shared_sessions() {
        let binding = SessionBinding::fresh(Prepared {
            control_channel_uri: Some("uds:///run/host.sock".into()),
        });
        let good = in_process_launch("s".into(), &binding);
        assert_eq!(binding.check(RuntimeClass::Multiplexed, &good), Ok(()));
        let cases = [
            SessionLaunch {
                session_bind_token: "other".into(),
                ..good.clone()
            },
            SessionLaunch {
                control_channel_uri: Some("uds:///run/replaced.sock".into()),
                ..good.clone()
            },
            SessionLaunch {
                external_session_id: String::new(),
                ..good.clone()
            },
            SessionLaunch {
                pid: Some(42),
                start_identity: Some("procfs:1".into()),
                ..good.clone()
            },
        ];
        for launch in cases {
            assert!(
                matches!(
                    binding.check(RuntimeClass::Multiplexed, &launch),
                    Err(PoolError::BindingMismatch(_))
                ),
                "{launch:?}"
            );
        }
        let subprocess = SessionLaunch {
            pid: Some(42),
            start_identity: Some("procfs:1".into()),
            control_channel_uri: None,
            ..good
        };
        let local = SessionBinding {
            control_channel_uri: None,
            ..binding
        };
        assert_eq!(
            local.check(RuntimeClass::PerSessionSubprocess, &subprocess),
            Ok(())
        );
        assert_ne!(new_bind_token(), new_bind_token());
    }

    #[tokio::test]
    async fn fake_turn_retry_returns_the_same_ack_without_replaying_input() {
        let fake = FakeAdapter::new("claude", RuntimeClass::PerSessionSubprocess);
        let launch = fake
            .spawn(&key("a"), &LaunchSpec::default(), &bare_binding())
            .await
            .unwrap();
        assert_eq!(
            fake.reconcile_turn(&launch, "i1").await,
            TurnReconcile::NotExecuted
        );
        let first = fake.deliver_turn(&launch, &turn("i1", 1)).await.unwrap();
        assert!(!first.runtime_ack_id.is_empty());
        assert_eq!(
            fake.deliver_turn(&launch, &turn("i1", 1)).await,
            Ok(first.clone())
        );
        assert_eq!(
            fake.reconcile_turn(&launch, "i1").await,
            TurnReconcile::Accepted(first)
        );
        assert_eq!(fake.delivered_turns(), vec![turn("i1", 1)]);
        fake.cancel_turn(&launch, &attempt("i1", 1)).await.unwrap();
        assert_eq!(
            fake.calls().last(),
            Some(&FakeCall::CancelTurn(attempt("i1", 1)))
        );
    }

    #[tokio::test]
    async fn local_v1_runs_in_process() {
        let adapter = adapter_for("local-v1").unwrap();
        let binding = bare_binding();
        let spec = LaunchSpec::default();
        let launch = adapter.spawn(&key("a"), &spec, &binding).await.unwrap();
        assert_eq!(
            (launch.pid, launch.control_channel_uri.as_deref()),
            (None, None)
        );
        assert_eq!(binding.check(RuntimeClass::InProcess, &launch), Ok(()));
        let resumed = adapter
            .resume(&key("a"), &spec, &launch.external_session_id, &binding)
            .await
            .unwrap();
        assert_eq!(resumed.external_session_id, launch.external_session_id);
        assert_eq!(
            adapter.terminate(&launch).await,
            Ok(TerminateOutcome::Unbound)
        );
    }

    #[test]
    fn terminate_refuses_bare_pid() {
        let launch = SessionLaunch {
            pid: Some(1),
            start_identity: None,
            ..in_process_launch("x".into(), &bare_binding())
        };
        assert!(matches!(
            terminate_verified(&ProcfsHost, &launch),
            Err(PoolError::Unverified(_))
        ));
    }
    #[cfg(target_os = "linux")]
    mod live_process {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        use std::process::{Child, Command};

        use super::*;
        use crate::process::Liveness;

        struct ReusedHost;
        impl ProcessHost for ReusedHost {
            fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
                Liveness::Reused
            }
        }

        struct Sleeper(Child);
        impl Drop for Sleeper {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        fn sleeper(group: i32) -> Sleeper {
            Sleeper(
                Command::new("sleep")
                    .arg("30")
                    .process_group(group)
                    .spawn()
                    .unwrap(),
            )
        }

        fn launch_of(child: &Sleeper, group_token: Option<String>) -> SessionLaunch {
            let pid = child.0.id();
            SessionLaunch {
                pid: Some(pid),
                start_identity: ProcfsHost::start_identity(pid),
                process_group_token: group_token,
                ..in_process_launch("s".into(), &bare_binding())
            }
        }

        fn leader_and_member() -> (Sleeper, Sleeper) {
            let leader = sleeper(0);
            let member = sleeper(i32::try_from(leader.0.id()).unwrap());
            (leader, member)
        }

        fn term_status(child: &mut Sleeper) -> Option<i32> {
            child.0.wait().unwrap().signal()
        }

        #[test]
        fn terminate_signals_only_the_leader_and_records_group_unverified() {
            let (mut leader, mut member) = leader_and_member();
            let token = process_group_token(leader.0.id());
            assert_eq!(
                terminate_verified(&ProcfsHost, &launch_of(&leader, Some(token))),
                Ok(TerminateOutcome::SignaledLeaderOnly)
            );
            assert_eq!(term_status(&mut leader), Some(15));
            assert!(member.0.try_wait().unwrap().is_none());
        }

        #[test]
        fn terminate_never_signals_a_reused_pgid() {
            let (mut other_leader, mut other_member) = leader_and_member();
            let reused_token = Some(process_group_token(other_leader.0.id()));
            let mut dead = sleeper(0);
            let dead_launch = launch_of(&dead, reused_token.clone());
            dead.0.kill().unwrap();
            dead.0.wait().unwrap();
            assert_eq!(
                terminate_verified(&ProcfsHost, &dead_launch),
                Ok(TerminateOutcome::NotRunning)
            );
            let mut live = sleeper(0);
            assert_eq!(
                terminate_verified(&ProcfsHost, &launch_of(&live, reused_token)),
                Ok(TerminateOutcome::SignaledLeaderOnly)
            );
            assert_eq!(term_status(&mut live), Some(15));
            assert!(other_leader.0.try_wait().unwrap().is_none());
            assert!(other_member.0.try_wait().unwrap().is_none());
        }

        #[test]
        fn terminate_refuses_identity_mismatch() {
            let mut child = sleeper(0);
            let token = process_group_token(child.0.id());
            let live = launch_of(&child, Some(token.clone()));
            let boot = live
                .start_identity
                .as_deref()
                .and_then(|identity| identity.rsplit_once(':'))
                .map(|(boot, _)| boot.to_owned())
                .unwrap();
            let stale = SessionLaunch {
                start_identity: Some(format!("{boot}:0")),
                ..live.clone()
            };
            assert_eq!(
                terminate_verified(&ProcfsHost, &stale),
                Ok(TerminateOutcome::NotRunning)
            );
            let legacy = SessionLaunch {
                start_identity: Some("procfs:0".into()),
                ..live
            };
            assert!(
                matches!(
                    terminate_verified(&ProcfsHost, &legacy),
                    Err(PoolError::Unverified(_))
                ),
                "a tick-only identity is never signalled"
            );
            assert_eq!(
                terminate_verified(&ReusedHost, &launch_of(&child, Some(token))),
                Ok(TerminateOutcome::NotRunning)
            );
            assert!(child.0.try_wait().unwrap().is_none());
        }

        #[test]
        fn terminate_reports_exited_process_as_not_running() {
            let mut child = sleeper(0);
            let launch = launch_of(&child, None);
            child.0.kill().unwrap();
            child.0.wait().unwrap();
            assert_eq!(
                terminate_verified(&ProcfsHost, &launch),
                Ok(TerminateOutcome::NotRunning)
            );
        }
    }

    #[test]
    fn pool_keeps_accounts_apart() {
        let pool = HarnessPool::new();
        assert!(pool.insert(key("acct-a"), warm("a", 20)).is_none());
        assert!(pool.insert(key("acct-b"), warm("b", 10)).is_none());
        assert_eq!(pool.len(), 2);
        assert_eq!(
            pool.get(&key("acct-a")).unwrap().launch.external_session_id,
            "a"
        );
        assert_eq!(
            pool.get(&key("acct-b")).unwrap().launch.external_session_id,
            "b"
        );
        assert_eq!(pool.lru_keys(), vec![key("acct-b"), key("acct-a")]);
        assert!(pool.touch(&key("acct-b"), 30));
        assert_eq!(pool.lru_keys(), vec![key("acct-a"), key("acct-b")]);
        assert_eq!(
            pool.remove(&key("acct-a"))
                .unwrap()
                .launch
                .external_session_id,
            "a"
        );
        assert!(pool.get(&key("acct-b")).is_some());
        assert!(!pool.touch(&key("acct-a"), 40));
    }

    #[tokio::test]
    async fn fake_adapter_counts_live_sessions_per_key() {
        let fake = FakeAdapter::new("claude", RuntimeClass::PerSessionSubprocess);
        let spec = LaunchSpec::default();
        let a = fake.spawn(&key("a"), &spec, &bare_binding()).await.unwrap();
        let b = fake.spawn(&key("b"), &spec, &bare_binding()).await.unwrap();
        assert!(a.pid.is_some() && a.start_identity.is_some());
        assert_eq!(
            (fake.live_sessions(&key("a")), fake.total_live_sessions()),
            (1, 2)
        );
        assert_eq!(fake.terminate(&a).await, Ok(TerminateOutcome::Signaled));
        assert_eq!(fake.terminate(&a).await, Ok(TerminateOutcome::NotRunning));
        assert_eq!(fake.live_sessions(&key("a")), 0);

        fake.fail_next_launch(PoolError::Launch("boom".into()));
        assert!(
            fake.resume(&key("b"), &spec, &b.external_session_id, &bare_binding())
                .await
                .is_err()
        );
        assert_eq!(fake.live_sessions(&key("b")), 1);
        fake.script_reattach(Ok(Reattached {
            launch: b,
            session_gen: 2,
        }));
        assert_eq!(
            fake.reattach(&key("b"), &bare_binding()).await,
            Err(ReattachRefused::NotReconnectable)
        );
        assert_eq!(fake.calls().len(), 6);
    }

    #[tokio::test]
    async fn fake_usage_over_150k_advises_the_parent_lead_once_per_crossing() {
        use crate::clock::ManualClock;
        use crate::daemon::DaemonConfig;
        use crate::fixture::{at, ids};
        use crate::harness::session_store::test_support::TempDir;
        use crate::mcp::advisories::{ADVISORY_MARKER_PREFIX, AdvisoryKind, HIGH_CONTEXT_TOKENS};

        let dir = TempDir::new("usage-bridge");
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .unwrap();
        daemon
            .host(|tx| {
                for (id, parent, role) in [
                    ("agent-usage-lead", ids::AGENT_COORDINATOR, "lead"),
                    ("agent-usage-worker", "agent-usage-lead", "implementer"),
                ] {
                    tx.put(v1::Agent {
                        r#ref: Some(tx.make_ref("agents", id, 1)),
                        parent_id: Some(parent.into()),
                        thread_id: format!("thread-{id}"),
                        role_key: role.into(),
                        state: Some(v1::AgentState::Running as i32),
                        ..Default::default()
                    });
                }
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();

        let bridge = AdvisoryBridge::new(daemon.clone(), Arc::new(AdvisoryTracker::new()));
        let fake = FakeAdapter::new("claude", RuntimeClass::PerSessionSubprocess)
            .with_observer(Arc::new(bridge));
        let worker = SessionKey {
            agent_id: "agent-usage-worker".into(),
            ..key("a")
        };
        let usage = |context_tokens| UsageSample {
            context_tokens,
            ..UsageSample::default()
        };
        let advisories = || {
            let marker = format!(
                "{ADVISORY_MARKER_PREFIX}{}:agent-usage-worker",
                AdvisoryKind::HighContext.as_str()
            );
            daemon.read(|state| {
                state
                    .rows::<v1::TranscriptItem>()
                    .values()
                    .filter(|item| item.thread_id == "thread-agent-usage-lead")
                    .filter(|item| {
                        matches!(&item.body, Some(v1::transcript_item::Body::Marker(m)) if m.marker_id == marker)
                    })
                    .count()
            })
        };

        fake.emit_usage(&worker, usage(HIGH_CONTEXT_TOKENS)).await;
        assert_eq!(advisories(), 0);
        fake.emit_usage(&worker, usage(HIGH_CONTEXT_TOKENS + 1_000))
            .await;
        assert_eq!(advisories(), 1);
        fake.emit_usage(&worker, usage(HIGH_CONTEXT_TOKENS + 50_000))
            .await;
        assert_eq!(advisories(), 1);
        daemon.shutdown();
    }

    #[tokio::test]
    async fn fake_multiplexed_reattach_verifies_the_live_binding() {
        let fake = FakeAdapter::new("codex", RuntimeClass::Multiplexed);
        let spec = LaunchSpec::default();
        let prepared = fake.prepare(&key("a"), &spec).await.unwrap();
        assert!(prepared.control_channel_uri.is_some());
        let binding = SessionBinding::fresh(prepared);
        let launch = fake.spawn(&key("a"), &spec, &binding).await.unwrap();
        assert_eq!(binding.check(RuntimeClass::Multiplexed, &launch), Ok(()));
        assert_eq!(
            fake.reattach(&key("a"), &binding).await,
            Ok(Reattached {
                launch: launch.clone(),
                session_gen: 1,
            })
        );
        for wrong in [
            SessionBinding {
                session_bind_token: new_bind_token(),
                ..binding.clone()
            },
            SessionBinding {
                session_gen: 2,
                ..binding.clone()
            },
            SessionBinding {
                resume_attempt_id: "other".into(),
                ..binding.clone()
            },
        ] {
            assert_eq!(
                fake.reattach(&key("a"), &wrong).await,
                Err(ReattachRefused::Mismatch)
            );
        }
        fake.script_reattach(Err(ReattachRefused::Mismatch));
        assert_eq!(
            fake.reattach(&key("a"), &binding).await,
            Err(ReattachRefused::Mismatch)
        );
        assert_eq!(fake.live_sessions(&key("a")), 1);
    }

    #[test]
    fn tool_suppression_policy_covers_all_canonical_roles() {
        assert_eq!(LaunchSpec::default().role(), None);
        let mut unknown = LaunchSpec::default();
        unknown
            .env
            .insert(ENV_AGENT_ROLE.to_owned(), "unknown-role".to_owned());
        assert_eq!(unknown.role(), None);
        let mut alias = LaunchSpec::default();
        alias
            .env
            .insert(ENV_AGENT_ROLE.to_owned(), "speccer".to_owned());
        assert_eq!(alias.role(), Some(CanonicalRole::Researcher));

        let mut read_only_count = 0usize;
        for role in CanonicalRole::ALL {
            let spec = LaunchSpec::default().with_role(role);
            assert_eq!(spec.role(), Some(role));
            let expected_ro = matches!(
                role,
                CanonicalRole::Researcher
                    | CanonicalRole::Reviewer
                    | CanonicalRole::SpecReviewer
                    | CanonicalRole::Watcher
            );
            assert_eq!(role_is_read_only(role), expected_ro, "{role:?}");
            if expected_ro {
                read_only_count += 1;
            }

            let claude = claude_disallowed_tools(Some(role));
            for tool in CLAUDE_COMPETING_ORCHESTRATION_TOOLS {
                assert!(claude.contains(tool), "{role:?} missing {tool}");
            }
            for tool in CLAUDE_WRITE_TOOLS {
                assert_eq!(claude.contains(tool), expected_ro, "{role:?} {tool}");
            }
            for coding_tool in ["Read", "Bash", "Grep", "Glob"] {
                assert!(
                    !claude.contains(&coding_tool),
                    "{role:?} must keep {coding_tool}"
                );
            }
            assert_eq!(claude_disallowed_tools_arg(Some(role)), claude.join(","));

            let opencode = opencode_disabled_tools(Some(role));
            for tool in OPENCODE_COMPETING_ORCHESTRATION_TOOLS {
                assert!(opencode.contains(tool), "{role:?} missing {tool}");
            }
            for tool in OPENCODE_WRITE_TOOLS {
                assert_eq!(opencode.contains(tool), expected_ro, "{role:?} {tool}");
            }

            let codex = codex_disabled_features(Some(role));
            assert!(codex.contains(&"features.multi_agent"));
            assert_eq!(
                codex.contains(&"features.apply_patch_freeform"),
                expected_ro,
                "{role:?}"
            );
        }
        assert_eq!(read_only_count, 4);
        assert_eq!(
            claude_disallowed_tools(None),
            CLAUDE_COMPETING_ORCHESTRATION_TOOLS
        );
        assert_eq!(
            opencode_disabled_tools(None),
            OPENCODE_COMPETING_ORCHESTRATION_TOOLS
        );
        assert_eq!(codex_disabled_features(None), vec!["features.multi_agent"]);
    }
}
