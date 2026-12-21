//! Non-blocking context advisories (doc 07 lines 30 and 84) and the lead direct-work nudge.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use akort_proto::v1;
use parking_lot::Mutex;

use crate::authz::CanonicalRole;
use crate::clock::ts;
use crate::daemon::AkortDaemon;
use crate::mcp::McpError;
use crate::mission::rotation::ContextSink;
use crate::state::DaemonState;

pub const HIGH_CONTEXT_TOKENS: u64 = 150_000;
pub const HIGH_CONTEXT_TOOL_CALLS: u64 = 30;
pub const RESEARCH_CHECKIN_INPUT_TOKENS: u64 = 15_000_000;
pub const RESEARCH_CHECKIN_ELAPSED: Duration = Duration::from_secs(20 * 60);
pub const LEAD_DIRECT_EDIT_FILES: usize = 2;
pub const LEAD_DIRECT_CHANGED_LOC: u64 = 40;
pub const LEAD_DIRECT_OUTPUT_BYTES: u64 = 4 * 1024;
pub const LEAD_DIRECT_ELAPSED: Duration = Duration::from_secs(10);

/// Marker ids with this prefix are classified as advisories on the normal preamble stream.
pub const ADVISORY_MARKER_PREFIX: &str = "advisory:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AdvisoryKind {
    HighContext,
    ResearchCheckin,
}

impl AdvisoryKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HighContext => "high_context_advisory",
            Self::ResearchCheckin => "research_checkin_advisory",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvisoryTrigger {
    pub kind: AdvisoryKind,
    pub agent_id: String,
    pub context_tokens: u64,
    pub input_tokens: u64,
    pub tool_calls: u64,
    pub elapsed: Duration,
}

impl AdvisoryTrigger {
    pub fn text(&self) -> String {
        match self.kind {
            AdvisoryKind::HighContext => format!(
                "Advisory: {} reached {}k context ({} calls). Let it finish its current slice if making steady progress; avoid piling new work onto it, and if remaining work can be parallelized, favor spawning fresh narrow slices instead of growing one monolithic worker.",
                self.agent_id,
                self.context_tokens / 1_000,
                self.tool_calls
            ),
            AdvisoryKind::ResearchCheckin => format!(
                "Advisory: researcher {} reached {}M input tokens ({}m elapsed). This is a check-in, not a stop: let it continue as-is, split remaining questions into narrower slices, or ask it to wrap up and report.",
                self.agent_id,
                self.input_tokens / 1_000_000,
                self.elapsed.as_secs() / 60
            ),
        }
    }

    fn marker_id(&self) -> String {
        format!(
            "{ADVISORY_MARKER_PREFIX}{}:{}",
            self.kind.as_str(),
            self.agent_id
        )
    }
}

/// Full identity of the session that produced a sample: its `session_handles` key and generation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct SampleSession {
    pub harness_key: String,
    pub provider_key: String,
    pub account_key: String,
    pub session_gen: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UsageSample {
    pub context_tokens: u64,
    pub cumulative_input_tokens: u64,
    pub elapsed: Duration,
    /// The producing session; `None` never arms a rotation.
    pub session: Option<SampleSession>,
    /// The runtime-reported tokens behind this sample; `None` records no `usage_calls` row.
    pub call: Option<CallUsage>,
}

/// Tokens of one runtime-reported usage unit (a model call, or a turn when the runtime only reports that); unreported fields stay 0/`None`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CallUsage {
    /// Unique within the producing session: the delivering `intent_key`, plus a step index for per-call runtimes.
    pub call_key: String,
    pub model_key: String,
    pub uncached_input_tokens: u64,
    pub cached_read_tokens: u64,
    pub cache_write_5m_tokens: u64,
    pub cache_write_1h_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub context_window_tokens: u64,
    pub cost_micros: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSample {
    pub command: String,
    pub output_bytes: u64,
    pub elapsed: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DirectWorkThreshold {
    FileEdits,
    ChangedLoc,
    CommandOutput,
    CommandDuration,
}

impl DirectWorkThreshold {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FileEdits => "file_edits",
            Self::ChangedLoc => "changed_loc",
            Self::CommandOutput => "command_output",
            Self::CommandDuration => "command_duration",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeadDelegationNudge {
    pub agent_id: String,
    pub threshold: DirectWorkThreshold,
}

impl LeadDelegationNudge {
    pub fn hint(&self) -> String {
        let what = match self.threshold {
            DirectWorkThreshold::FileEdits => "edited more than 2 files directly",
            DirectWorkThreshold::ChangedLoc => "changed more than 40 lines directly",
            DirectWorkThreshold::CommandOutput => "ran a command with more than 4 KiB output",
            DirectWorkThreshold::CommandDuration => "ran a command longer than 10s",
        };
        format!(
            "lead_delegation_nudge: you {what}; delegate edits to akort.implement and builds/tests to akort.run_tests"
        )
    }
}

/// `lead_direct_work` sink; migration 0007's `guardrail_events.kind` CHECK does not admit that kind yet.
pub trait DirectWorkTelemetry: Send + Sync {
    fn lead_direct_work(&self, nudge: &LeadDelegationNudge, counts: DirectWorkCounts);
}

/// The lead's direct-work totals at the moment a nudge threshold was crossed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectWorkCounts {
    pub edited_files: u64,
    pub changed_loc: u64,
}

#[derive(Debug, Default)]
struct AgentCounters {
    tool_calls: u64,
    context_tokens: u64,
    input_tokens: u64,
    elapsed: Duration,
    fired: BTreeSet<AdvisoryKind>,
    in_flight: BTreeSet<AdvisoryKind>,
    edited_files: BTreeSet<String>,
    changed_loc: u64,
    nudged: BTreeSet<DirectWorkThreshold>,
    pending_nudges: VecDeque<LeadDelegationNudge>,
}

impl AgentCounters {
    fn trigger(&self, kind: AdvisoryKind, agent_id: &str) -> AdvisoryTrigger {
        AdvisoryTrigger {
            kind,
            agent_id: agent_id.to_owned(),
            context_tokens: self.context_tokens,
            input_tokens: self.input_tokens,
            tool_calls: self.tool_calls,
            elapsed: self.elapsed,
        }
    }

    fn fire_once(
        &mut self,
        kind: AdvisoryKind,
        crossed: bool,
        agent_id: &str,
    ) -> Option<AdvisoryTrigger> {
        (crossed && !self.fired.contains(&kind) && self.in_flight.insert(kind))
            .then(|| self.trigger(kind, agent_id))
    }

    fn high_context(&mut self, role: CanonicalRole, agent_id: &str) -> Option<AdvisoryTrigger> {
        let crossed = role != CanonicalRole::Root
            && (self.context_tokens > HIGH_CONTEXT_TOKENS
                || self.tool_calls > HIGH_CONTEXT_TOOL_CALLS);
        self.fire_once(AdvisoryKind::HighContext, crossed, agent_id)
    }

    fn research(&mut self, role: CanonicalRole, agent_id: &str) -> Option<AdvisoryTrigger> {
        let crossed = role == CanonicalRole::Researcher
            && (self.input_tokens >= RESEARCH_CHECKIN_INPUT_TOKENS
                || self.elapsed >= RESEARCH_CHECKIN_ELAPSED);
        self.fire_once(AdvisoryKind::ResearchCheckin, crossed, agent_id)
    }
}

/// In-memory per-session counters fed by the gateway (tool calls) and the harness (`record_*`).
#[derive(Default)]
pub struct AdvisoryTracker {
    agents: Mutex<HashMap<String, AgentCounters>>,
    telemetry: OnceLock<Arc<dyn DirectWorkTelemetry>>,
    context_sink: OnceLock<Arc<dyn ContextSink>>,
}

impl AdvisoryTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_telemetry(self, sink: Arc<dyn DirectWorkTelemetry>) -> Self {
        self.set_direct_work_sink(sink);
        self
    }

    /// First sink wins; the gateway shares the tracker, so wiring happens once after the daemon exists.
    pub fn set_direct_work_sink(&self, sink: Arc<dyn DirectWorkTelemetry>) {
        let _ = self.telemetry.set(sink);
    }

    pub fn set_context_sink(&self, sink: Arc<dyn ContextSink>) {
        let _ = self.context_sink.set(sink);
    }

    pub fn record_tool_call(&self, agent_id: &str, role: CanonicalRole) -> Option<AdvisoryTrigger> {
        let mut agents = self.agents.lock();
        let counters = agents.entry(agent_id.to_owned()).or_default();
        counters.tool_calls += 1;
        counters.high_context(role, agent_id)
    }

    pub fn record_usage(
        &self,
        agent_id: &str,
        role: CanonicalRole,
        sample: UsageSample,
    ) -> Vec<AdvisoryTrigger> {
        let triggers = {
            let mut agents = self.agents.lock();
            let counters = agents.entry(agent_id.to_owned()).or_default();
            counters.context_tokens = sample.context_tokens;
            counters.input_tokens = counters.input_tokens.max(sample.cumulative_input_tokens);
            counters.elapsed = counters.elapsed.max(sample.elapsed);
            [
                counters.high_context(role, agent_id),
                counters.research(role, agent_id),
            ]
            .into_iter()
            .flatten()
            .collect()
        };
        if let Some(sink) = self.context_sink.get() {
            sink.observe(
                agent_id,
                role,
                sample.context_tokens,
                sample.session.as_ref(),
            );
        }
        triggers
    }

    pub fn record_file_edit(
        &self,
        agent_id: &str,
        role: CanonicalRole,
        path: &str,
        changed_loc: u64,
    ) -> Option<LeadDelegationNudge> {
        if role != CanonicalRole::Lead {
            return None;
        }
        let mut agents = self.agents.lock();
        let counters = agents.entry(agent_id.to_owned()).or_default();
        counters.edited_files.insert(path.to_owned());
        counters.changed_loc += changed_loc;
        let crossed = [
            (
                DirectWorkThreshold::FileEdits,
                counters.edited_files.len() > LEAD_DIRECT_EDIT_FILES,
            ),
            (
                DirectWorkThreshold::ChangedLoc,
                counters.changed_loc > LEAD_DIRECT_CHANGED_LOC,
            ),
        ];
        self.nudge(counters, agent_id, &crossed)
    }

    pub fn record_command(
        &self,
        agent_id: &str,
        role: CanonicalRole,
        sample: &CommandSample,
    ) -> Option<LeadDelegationNudge> {
        if role != CanonicalRole::Lead || is_read_only_check(&sample.command) {
            return None;
        }
        let mut agents = self.agents.lock();
        let counters = agents.entry(agent_id.to_owned()).or_default();
        let crossed = [
            (
                DirectWorkThreshold::CommandOutput,
                sample.output_bytes > LEAD_DIRECT_OUTPUT_BYTES,
            ),
            (
                DirectWorkThreshold::CommandDuration,
                sample.elapsed > LEAD_DIRECT_ELAPSED,
            ),
        ];
        self.nudge(counters, agent_id, &crossed)
    }

    /// The oldest unsurfaced nudge for `agent_id`, consumed by the next `next_step` rail.
    pub fn take_nudge(&self, agent_id: &str) -> Option<LeadDelegationNudge> {
        self.agents
            .lock()
            .get_mut(agent_id)?
            .pending_nudges
            .pop_front()
    }

    pub fn reset_agent(&self, agent_id: &str) {
        self.agents.lock().remove(agent_id);
    }

    /// Delivers `trigger` and counts the crossing as consumed only once the write succeeded.
    pub async fn deliver(
        &self,
        daemon: &AkortDaemon,
        trigger: &AdvisoryTrigger,
    ) -> Result<Option<String>, McpError> {
        self.settle_after(trigger, write_advisory(daemon, trigger))
            .await
    }

    /// A failed or cancelled write releases the crossing so the next sample re-emits it.
    async fn settle_after(
        &self,
        trigger: &AdvisoryTrigger,
        write: impl Future<Output = Result<Option<String>, McpError>>,
    ) -> Result<Option<String>, McpError> {
        let mut settle = Settle {
            tracker: self,
            trigger,
            delivered: false,
        };
        let result = write.await;
        settle.delivered = result.is_ok();
        result
    }

    fn nudge(
        &self,
        counters: &mut AgentCounters,
        agent_id: &str,
        crossed: &[(DirectWorkThreshold, bool)],
    ) -> Option<LeadDelegationNudge> {
        let mut first = None;
        for threshold in crossed
            .iter()
            .filter(|(_, hit)| *hit)
            .map(|(threshold, _)| *threshold)
        {
            if !counters.nudged.insert(threshold) {
                continue;
            }
            let nudge = LeadDelegationNudge {
                agent_id: agent_id.to_owned(),
                threshold,
            };
            if let Some(sink) = self.telemetry.get() {
                let counts = DirectWorkCounts {
                    edited_files: counters.edited_files.len() as u64,
                    changed_loc: counters.changed_loc,
                };
                sink.lead_direct_work(&nudge, counts);
            }
            counters.pending_nudges.push_back(nudge.clone());
            first.get_or_insert(nudge);
        }
        first
    }
}

struct Settle<'a> {
    tracker: &'a AdvisoryTracker,
    trigger: &'a AdvisoryTrigger,
    delivered: bool,
}

impl Drop for Settle<'_> {
    fn drop(&mut self) {
        let mut agents = self.tracker.agents.lock();
        let Some(counters) = agents.get_mut(&self.trigger.agent_id) else {
            return;
        };
        if counters.in_flight.remove(&self.trigger.kind) && self.delivered {
            counters.fired.insert(self.trigger.kind);
        }
    }
}

/// Fast read-only checks exempt from the lead direct-exec counter (doc 07 line 30).
/// Only gates a non-blocking nudge, never execution, so repo-configured git helpers (fsmonitor) are not a security boundary here.
pub fn is_read_only_check(command: &str) -> bool {
    let command = command.trim();
    if command.is_empty()
        || command.chars().any(|c| {
            matches!(
                c,
                ';' | '&' | '|' | '>' | '<' | '`' | '$' | '\n' | '\'' | '"' | '\\' | '(' | ')'
            )
        })
    {
        return false;
    }
    let words: Vec<&str> = command.split_whitespace().collect();
    match words.as_slice() {
        ["ls", ..] => true,
        ["rg", args @ ..] => args.iter().all(|arg| !rg_runs_programs(arg)),
        ["git", sub, args @ ..] if GIT_READ_ONLY_SUBCOMMANDS.contains(sub) => {
            args.iter().all(|arg| !git_runs_programs(arg))
                && (*sub != "diff" || args.contains(&"--stat"))
        }
        _ => false,
    }
}

const GIT_READ_ONLY_SUBCOMMANDS: [&str; 8] = [
    "status",
    "diff",
    "log",
    "show",
    "blame",
    "ls-files",
    "rev-parse",
    "grep",
];

const GIT_PROGRAM_OPTIONS: [&str; 6] = [
    "--output",
    "--ext-diff",
    "--textconv",
    "--exec-path",
    "--open-files-in-pager",
    "--config-env",
];

/// `--pre`/`--pre-glob`/`--hostname-bin` run a program; `-z` spawns decompressors.
fn rg_runs_programs(arg: &str) -> bool {
    let name = arg.split('=').next().unwrap_or(arg);
    matches!(
        name,
        "--pre" | "--pre-glob" | "--hostname-bin" | "--search-zip"
    ) || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('z'))
}

/// Git accepts unambiguous long-option abbreviations, so any prefix of a program option is refused.
fn git_runs_programs(arg: &str) -> bool {
    let name = arg.split('=').next().unwrap_or(arg);
    name == "-c"
        || name.starts_with("-O")
        || (name.starts_with("--")
            && name.len() > 2
            && GIT_PROGRAM_OPTIONS
                .iter()
                .any(|option| option.starts_with(name)))
}

/// The parent that receives `agent_id`'s advisories: only a `lead`, never Root or other coordinators.
pub fn advisory_recipient<'a>(state: &'a DaemonState, agent_id: &str) -> Option<&'a v1::Agent> {
    let parent_id = state.get::<v1::Agent>(agent_id)?.parent_id.as_deref()?;
    let parent = state.get::<v1::Agent>(parent_id)?;
    (CanonicalRole::parse(&parent.role_key) == Some(CanonicalRole::Lead)).then_some(parent)
}

/// Appends the advisory to the parent lead's thread so it rides that lead's normal preamble stream.
/// The marker id is the durable dedup key: re-delivery after a restart finds it and writes nothing.
async fn write_advisory(
    daemon: &AkortDaemon,
    trigger: &AdvisoryTrigger,
) -> Result<Option<String>, McpError> {
    let trigger = trigger.clone();
    daemon
        .host(move |tx| {
            let Some(parent) = advisory_recipient(tx.state(), &trigger.agent_id).cloned() else {
                return Ok(None);
            };
            let marker_id = trigger.marker_id();
            let mut last_ordinal = 0;
            let mut already_emitted = false;
            for item in tx
                .rows::<v1::TranscriptItem>()
                .values()
                .filter(|item| item.thread_id == parent.thread_id)
            {
                last_ordinal = last_ordinal.max(item.ordinal);
                already_emitted |= matches!(
                    &item.body,
                    Some(v1::transcript_item::Body::Marker(m)) if m.marker_id == marker_id
                );
            }
            if already_emitted {
                return Ok(Some(crate::state::ref_id(&parent.r#ref)));
            }
            let ordinal = last_ordinal + 1;
            let turn_id = tx
                .internal_ref()
                .agents
                .get(crate::state::ref_id(&parent.r#ref).as_str())
                .map(|meta| meta.turn_id.clone())
                .unwrap_or_default();
            let item_id = tx.next_id("transcript");
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &item_id, 1)),
                thread_id: parent.thread_id.clone(),
                turn_id,
                wave_id: parent.wave_id.clone().unwrap_or_default(),
                ordinal,
                occurred_at: Some(ts(tx.now)),
                body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
                    marker_id,
                    label: trigger.text(),
                })),
                attachments: Vec::new(),
                citations: Vec::new(),
            });
            Ok(Some(crate::state::ref_id(&parent.r#ref)))
        })
        .await?
        .map_err(|rej| McpError::from_issue(rej.issue()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<(DirectWorkThreshold, DirectWorkCounts)>>);

    impl DirectWorkTelemetry for RecordingSink {
        fn lead_direct_work(&self, nudge: &LeadDelegationNudge, counts: DirectWorkCounts) {
            self.0.lock().push((nudge.threshold, counts));
        }
    }

    fn counts(edited_files: u64, changed_loc: u64) -> DirectWorkCounts {
        DirectWorkCounts {
            edited_files,
            changed_loc,
        }
    }

    type Observed = (String, CanonicalRole, u64, Option<SampleSession>);

    #[derive(Default)]
    struct RecordingContextSink(Mutex<Vec<Observed>>);

    impl ContextSink for RecordingContextSink {
        fn observe(
            &self,
            agent_id: &str,
            role: CanonicalRole,
            context_tokens: u64,
            session: Option<&SampleSession>,
        ) {
            self.0
                .lock()
                .push((agent_id.to_owned(), role, context_tokens, session.cloned()));
        }
    }

    #[test]
    fn record_usage_reports_context_tokens_to_the_late_bound_sink() {
        let tracker = AdvisoryTracker::new();
        let sample = |context_tokens| UsageSample {
            context_tokens,
            ..Default::default()
        };
        tracker.record_usage("lead", CanonicalRole::Lead, sample(10));
        let sink = Arc::new(RecordingContextSink::default());
        tracker.set_context_sink(sink.clone());
        tracker.set_context_sink(Arc::new(RecordingContextSink::default()));
        tracker.record_usage("lead", CanonicalRole::Lead, sample(250_000));
        let session = SampleSession {
            harness_key: "claude".into(),
            provider_key: "anthropic".into(),
            account_key: "acct".into(),
            session_gen: 4,
        };
        tracker.record_usage(
            "lead",
            CanonicalRole::Lead,
            UsageSample {
                session: Some(session.clone()),
                ..sample(260_000)
            },
        );
        assert_eq!(
            *sink.0.lock(),
            [
                ("lead".to_owned(), CanonicalRole::Lead, 250_000, None),
                (
                    "lead".to_owned(),
                    CanonicalRole::Lead,
                    260_000,
                    Some(session)
                )
            ]
        );
    }

    #[test]
    fn direct_work_sink_can_be_set_after_construction() {
        let sink = Arc::new(RecordingSink::default());
        let tracker = AdvisoryTracker::new();
        tracker.set_direct_work_sink(sink.clone());
        for path in ["a.rs", "b.rs", "c.rs"] {
            tracker.record_file_edit("lead", CanonicalRole::Lead, path, 1);
        }
        assert_eq!(
            *sink.0.lock(),
            [(DirectWorkThreshold::FileEdits, counts(3, 3))]
        );
    }

    #[test]
    fn high_context_fires_once_per_worker_on_calls_or_tokens() {
        let tracker = AdvisoryTracker::new();
        let fired: Vec<_> = (0..40)
            .filter_map(|_| tracker.record_tool_call("w1", CanonicalRole::Implementer))
            .collect();
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].tool_calls, HIGH_CONTEXT_TOOL_CALLS + 1);
        assert!(
            tracker
                .record_usage(
                    "w1",
                    CanonicalRole::Implementer,
                    UsageSample {
                        context_tokens: 400_000,
                        ..Default::default()
                    }
                )
                .is_empty()
        );

        let sample = UsageSample {
            context_tokens: HIGH_CONTEXT_TOKENS,
            ..Default::default()
        };
        assert!(
            tracker
                .record_usage("w2", CanonicalRole::Tester, sample)
                .is_empty()
        );
        let sample = UsageSample {
            context_tokens: HIGH_CONTEXT_TOKENS + 1,
            ..Default::default()
        };
        let fired = tracker.record_usage("w2", CanonicalRole::Tester, sample);
        assert_eq!(
            fired.iter().map(|t| t.kind).collect::<Vec<_>>(),
            [AdvisoryKind::HighContext]
        );
        assert!(
            fired[0]
                .text()
                .starts_with("Advisory: w2 reached 150k context (0 calls). Let it finish")
        );

        for _ in 0..40 {
            assert_eq!(tracker.record_tool_call("root", CanonicalRole::Root), None);
        }
    }

    #[test]
    fn research_checkin_fires_once_on_tokens_or_elapsed_and_is_calm() {
        let tracker = AdvisoryTracker::new();
        let below = UsageSample {
            context_tokens: 10_000,
            cumulative_input_tokens: RESEARCH_CHECKIN_INPUT_TOKENS - 1,
            elapsed: RESEARCH_CHECKIN_ELAPSED - Duration::from_secs(1),
            ..Default::default()
        };
        assert!(
            tracker
                .record_usage("r1", CanonicalRole::Researcher, below.clone())
                .is_empty()
        );
        let at_time = UsageSample {
            elapsed: RESEARCH_CHECKIN_ELAPSED,
            ..below
        };
        let fired = tracker.record_usage("r1", CanonicalRole::Researcher, at_time.clone());
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].kind, AdvisoryKind::ResearchCheckin);
        let text = fired[0].text();
        assert!(
            text.contains("not a stop") && !text.to_lowercase().contains("kill"),
            "{text}"
        );
        let more = UsageSample {
            cumulative_input_tokens: 40_000_000,
            ..at_time
        };
        assert!(
            tracker
                .record_usage("r1", CanonicalRole::Researcher, more)
                .is_empty()
        );

        let tokens = UsageSample {
            cumulative_input_tokens: RESEARCH_CHECKIN_INPUT_TOKENS,
            ..Default::default()
        };
        assert_eq!(
            tracker
                .record_usage("r2", CanonicalRole::Researcher, tokens.clone())
                .len(),
            1
        );
        assert!(
            tracker
                .record_usage("i1", CanonicalRole::Implementer, tokens)
                .is_empty()
        );
    }

    #[test]
    fn lead_nudge_fires_once_per_threshold_crossing_and_logs_telemetry() {
        let sink = Arc::new(RecordingSink::default());
        let tracker = AdvisoryTracker::new().with_telemetry(sink.clone());
        assert_eq!(
            tracker.record_file_edit("lead", CanonicalRole::Lead, "a.rs", 5),
            None
        );
        assert_eq!(
            tracker.record_file_edit("lead", CanonicalRole::Lead, "b.rs", 5),
            None
        );
        assert_eq!(
            tracker.record_file_edit("lead", CanonicalRole::Lead, "a.rs", 5),
            None
        );
        let nudge = tracker
            .record_file_edit("lead", CanonicalRole::Lead, "c.rs", 5)
            .expect("3rd file");
        assert_eq!(nudge.threshold, DirectWorkThreshold::FileEdits);
        assert_eq!(
            tracker.record_file_edit("lead", CanonicalRole::Lead, "d.rs", 5),
            None
        );
        let loc = tracker
            .record_file_edit("lead", CanonicalRole::Lead, "d.rs", 30)
            .expect("loc");
        assert_eq!(loc.threshold, DirectWorkThreshold::ChangedLoc);
        assert_eq!(
            tracker.record_file_edit("lead", CanonicalRole::Lead, "e.rs", 500),
            None
        );

        let big = CommandSample {
            command: "cargo build".into(),
            output_bytes: 8_192,
            elapsed: Duration::from_secs(1),
        };
        assert_eq!(
            tracker
                .record_command("lead", CanonicalRole::Lead, &big)
                .unwrap()
                .threshold,
            DirectWorkThreshold::CommandOutput
        );
        assert_eq!(
            tracker.record_command("lead", CanonicalRole::Lead, &big),
            None
        );
        let slow = CommandSample {
            output_bytes: 10,
            elapsed: Duration::from_secs(11),
            ..big.clone()
        };
        assert_eq!(
            tracker
                .record_command("lead", CanonicalRole::Lead, &slow)
                .unwrap()
                .threshold,
            DirectWorkThreshold::CommandDuration
        );
        assert_eq!(
            tracker.record_command("lead", CanonicalRole::Lead, &slow),
            None
        );

        assert_eq!(
            *sink.0.lock(),
            [
                (DirectWorkThreshold::FileEdits, counts(3, 20)),
                (DirectWorkThreshold::ChangedLoc, counts(4, 55)),
                (DirectWorkThreshold::CommandOutput, counts(5, 555)),
                (DirectWorkThreshold::CommandDuration, counts(5, 555))
            ]
        );
        let queued: Vec<_> = std::iter::from_fn(|| tracker.take_nudge("lead"))
            .map(|n| n.threshold)
            .collect();
        assert_eq!(
            queued,
            [
                DirectWorkThreshold::FileEdits,
                DirectWorkThreshold::ChangedLoc,
                DirectWorkThreshold::CommandOutput,
                DirectWorkThreshold::CommandDuration
            ]
        );
        assert_eq!(tracker.take_nudge("lead"), None);

        for _ in 0..5 {
            assert_eq!(
                tracker.record_file_edit("impl", CanonicalRole::Implementer, "x.rs", 100),
                None
            );
        }
        tracker.reset_agent("lead");
        assert_eq!(
            tracker
                .record_command("lead", CanonicalRole::Lead, &big)
                .unwrap()
                .threshold,
            DirectWorkThreshold::CommandOutput
        );
    }

    fn crossed_trigger(tracker: &AdvisoryTracker) -> AdvisoryTrigger {
        (0..=HIGH_CONTEXT_TOOL_CALLS)
            .filter_map(|_| tracker.record_tool_call("w1", CanonicalRole::Implementer))
            .next()
            .expect("crossing")
    }

    #[tokio::test]
    async fn failed_write_releases_the_crossing_and_the_retry_emits_once() {
        let tracker = AdvisoryTracker::new();
        let trigger = crossed_trigger(&tracker);
        let failed = tracker
            .settle_after(
                &trigger,
                std::future::ready(Err(McpError::NotFound("disk".into()))),
            )
            .await;
        assert!(failed.is_err());

        let retry = tracker
            .record_tool_call("w1", CanonicalRole::Implementer)
            .expect("crossing survives a failed write");
        assert_eq!(retry.kind, AdvisoryKind::HighContext);
        let sent = tracker
            .settle_after(&retry, std::future::ready(Ok(Some("lead".into()))))
            .await;
        assert_eq!(sent.unwrap().as_deref(), Some("lead"));
        for _ in 0..5 {
            assert_eq!(
                tracker.record_tool_call("w1", CanonicalRole::Implementer),
                None
            );
        }
    }

    #[tokio::test]
    async fn crossing_is_held_while_a_write_is_in_flight_and_released_on_cancel() {
        let tracker = AdvisoryTracker::new();
        let trigger = crossed_trigger(&tracker);
        tracker
            .settle_after(&trigger, async {
                assert_eq!(
                    tracker.record_tool_call("w1", CanonicalRole::Implementer),
                    None,
                    "no duplicate emission while the write is pending"
                );
                Ok(Some("lead".into()))
            })
            .await
            .unwrap();

        let tracker = AdvisoryTracker::new();
        let trigger = crossed_trigger(&tracker);
        let mut write = Box::pin(tracker.settle_after(&trigger, std::future::pending()));
        tokio::select! {
            biased;
            _ = write.as_mut() => unreachable!("pending write completed"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(
            tracker.record_tool_call("w1", CanonicalRole::Implementer),
            None
        );
        drop(write);
        assert!(
            tracker
                .record_tool_call("w1", CanonicalRole::Implementer)
                .is_some(),
            "a cancelled write must not consume the crossing"
        );
    }

    #[test]
    fn two_nudges_are_queued_and_delivered_in_order() {
        let tracker = AdvisoryTracker::new();
        let first = tracker.record_file_edit("lead", CanonicalRole::Lead, "a.rs", 50);
        assert_eq!(
            first.map(|n| n.threshold),
            Some(DirectWorkThreshold::ChangedLoc)
        );
        tracker.record_file_edit("lead", CanonicalRole::Lead, "b.rs", 0);
        let second = tracker.record_file_edit("lead", CanonicalRole::Lead, "c.rs", 0);
        assert_eq!(
            second.map(|n| n.threshold),
            Some(DirectWorkThreshold::FileEdits)
        );
        assert_eq!(
            [
                tracker.take_nudge("lead").map(|n| n.threshold),
                tracker.take_nudge("lead").map(|n| n.threshold),
                tracker.take_nudge("lead").map(|n| n.threshold),
            ],
            [
                Some(DirectWorkThreshold::ChangedLoc),
                Some(DirectWorkThreshold::FileEdits),
                None
            ]
        );
    }

    #[tokio::test]
    async fn restart_does_not_re_emit_a_persisted_advisory() {
        use crate::clock::ManualClock;
        use crate::daemon::DaemonConfig;
        use crate::fixture::{at, ids};
        use crate::harness::session_store::test_support::TempDir;

        let dir = TempDir::new("advisory-restart");
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .unwrap();
        daemon
            .host(|tx| {
                for (id, parent, role) in [
                    ("agent-rs-lead", ids::AGENT_COORDINATOR, "lead"),
                    ("w1", "agent-rs-lead", "implementer"),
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
        let markers = || {
            daemon.read(|state| {
                state
                    .rows::<v1::TranscriptItem>()
                    .values()
                    .filter(|item| item.thread_id == "thread-agent-rs-lead")
                    .filter(|item| matches!(&item.body, Some(v1::transcript_item::Body::Marker(_))))
                    .count()
            })
        };

        let before = AdvisoryTracker::new();
        let trigger = crossed_trigger(&before);
        before.deliver(&daemon, &trigger).await.unwrap();
        assert_eq!(markers(), 1);

        let after_restart = AdvisoryTracker::new();
        let trigger = crossed_trigger(&after_restart);
        let to = after_restart.deliver(&daemon, &trigger).await.unwrap();
        assert_eq!(to.as_deref(), Some("agent-rs-lead"));
        assert_eq!(markers(), 1, "marker id is the durable dedup key");
        daemon.shutdown();
    }

    #[test]
    fn read_only_checks_are_exempt_from_the_direct_exec_counter() {
        for exempt in [
            "git status",
            "git status --short",
            "git diff --stat",
            "git diff --stat HEAD~1",
            "git log --oneline -n 5",
            "git show HEAD",
            "git blame src/main.rs",
            "git ls-files",
            "git rev-parse HEAD",
            "git grep foo",
            "rg -n foo src",
            "rg --no-heading --glob *.rs foo",
            "ls -la",
            "  ls  ",
        ] {
            assert!(is_read_only_check(exempt), "{exempt}");
        }
        for counted in [
            "rg --pre cat foo",
            "rg --pre=cat foo",
            "rg --pre-glob *.x foo",
            "rg --pre-glob=*.x foo",
            "rg --hostname-bin=x foo",
            "rg -z foo",
            "rg -nz foo",
            "rg --search-zip foo",
            "git -c core.pager=x status",
            "git -c core.fsmonitor=x status",
            "git --exec-path=/tmp status",
            "git -C /tmp status",
            "git push",
            "git status -c x=y",
            "git diff --stat --ext-diff",
            "git diff --stat --ext",
            "git diff --stat --textconv",
            "git log --output=f",
            "git log --out=f",
            "git grep -Ovim foo",
            "git grep --open-files-in-pager=x foo",
            "git config core.pager x",
            "FOO=1 rg foo",
            "rg \"--pre=x\" foo",
            "git diff",
            "git diff HEAD",
            "cargo test",
            "rg foo | head",
            "ls; rm -rf x",
            "git status && cargo build",
            "ls > out",
            "rg $(cat f)",
            "cat big.log",
            "",
        ] {
            assert!(!is_read_only_check(counted), "{counted}");
        }
        let tracker = AdvisoryTracker::new();
        let huge_rg = CommandSample {
            command: "rg -n TODO".into(),
            output_bytes: 1 << 20,
            elapsed: Duration::from_secs(60),
        };
        assert_eq!(
            tracker.record_command("lead", CanonicalRole::Lead, &huge_rg),
            None
        );
        assert_eq!(tracker.take_nudge("lead"), None);
    }
}
