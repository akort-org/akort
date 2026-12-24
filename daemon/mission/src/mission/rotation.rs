//! Lead context rotation: threshold observation, durable fenced intents and their application.

use std::future::Future;

use akort_proto::v1;
use prost::Message;
use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};
use tonic::Status;

use crate::authz::CanonicalRole;
use crate::clock::ts;
use crate::error::{Rejection, issue, not_found};
use crate::harness::session_store::{HandleState, resume_fence};
use crate::mcp::advisories::{
    ADVISORY_MARKER_PREFIX, DirectWorkCounts, LeadDelegationNudge, SampleSession, UsageSample,
};
use crate::mcp::preamble::{MAX_DELTA_PREAMBLE_TOKENS, estimate_tokens};
use crate::mission::citations::next_ordinal;
use crate::mission::{RestartRotation, restart_in_tx};
use crate::plan_engine::review_gates::{context_window_for, family_of};
use crate::state::{
    ActiveAttempt, AgentMeta, DaemonState, RotationIntent, RotationState, agent_state,
};
use crate::storage::Tx;
use akort_proto::v1::IssueCode;

/// Receives each usage sample's context size from `AdvisoryTracker::record_usage`.
pub trait ContextSink: Send + Sync {
    /// `session` identifies the producing session; only a sample from the live session may arm a rotation.
    fn observe(
        &self,
        agent_id: &str,
        role: CanonicalRole,
        context_tokens: u64,
        session: Option<&SampleSession>,
    );
}

/// The existing lead direct-work telemetry seam; `RotationSink` writes `lead_direct_work_counters`.
pub use crate::mcp::advisories::DirectWorkTelemetry as DirectWorkSink;

pub const ROTATION_ADVISORY_TOKENS: u64 = 160_000;
pub const ROTATION_CAP_TOKENS: u64 = 220_000;
pub const ROTATION_CAP_SMALL_WINDOW_TOKENS: u64 = 190_000;
pub const PERSIST_COALESCE_TOKENS: u64 = 8_000;
/// Header the preamble puts before the first critical entry (`render_delta` in mcp/preamble.rs).
const CRITICAL_ENVELOPE_HEAD: &str = "[DELTA CRITICAL]\n";
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
/// Longest tool name the preamble's overflow pointer can quote, rounded up.
const OVERFLOW_TOOL_NAME_BOUND_BYTES: usize = 32;
const SEED_LABEL_PREFIX: &str = "rotation_seed:";
const ROTATION_ADVISORY_KIND: &str = "rotation_advisory";
/// Every threshold any route can use; crossing one always persists so the writer evaluates it.
const BAND_EDGES: [u64; 3] = [
    ROTATION_ADVISORY_TOKENS,
    ROTATION_CAP_SMALL_WINDOW_TOKENS,
    ROTATION_CAP_TOKENS,
];

fn rotates(role: CanonicalRole) -> bool {
    matches!(role, CanonicalRole::Lead | CanonicalRole::SubCoordinator)
}

#[doc(hidden)]
pub fn band(tokens: u64) -> usize {
    BAND_EDGES.iter().filter(|edge| tokens >= **edge).count()
}

/// Hard cap for the agent's pinned route: 190k for Anthropic or windows of at most 200k, else 220k.
pub fn hard_cap(state: &DaemonState, agent_id: &str) -> u64 {
    let route = state
        .get::<v1::Pin>(agent_id)
        .and_then(|pin| pin.route.clone())
        .unwrap_or_default();
    let (harness, model) = (route.harness_key.as_str(), route.model_key.as_str());
    if family_of(harness, model) == "anthropic" || context_window_for(harness, model) <= 200_000 {
        ROTATION_CAP_SMALL_WINDOW_TOKENS
    } else {
        ROTATION_CAP_TOKENS
    }
}

/// §6.3 durable seed record (`Artifact` + chunk `<id>/0`), keyed by the per-agent rotation_gen: session_gen restarts per session key.
pub fn seed_record_id(agent_id: &str, rotation_gen: u64) -> String {
    format!("rotation-seed:{agent_id}:{rotation_gen}")
}

fn seed_marker_id(agent_id: &str, rotation_gen: u64) -> String {
    format!("{SEED_LABEL_PREFIX}{agent_id}:{rotation_gen}")
}

/// Canonical source identity, stored as the seed record's `source_revision`.
fn source_tag(session: &SampleSession) -> String {
    format!(
        "session:{}:{}:{}:{}",
        hex::encode(&session.harness_key),
        hex::encode(&session.provider_key),
        hex::encode(&session.account_key),
        session.session_gen
    )
}

/// The source session identity an intent was recorded from.
fn intent_source<'a>(state: &'a DaemonState, intent: &RotationIntent) -> Option<&'a str> {
    let record = state.get::<v1::Artifact>(intent.seed_ref.as_deref()?)?;
    Some(record.source_revision.as_str())
}

/// The seed record's `source_revision` for `key`'s session at `session_gen`; `None` for a negative gen.
pub fn session_source_tag(
    key: &crate::harness::pool::SessionKey,
    session_gen: i64,
) -> Option<String> {
    Some(source_tag(&SampleSession {
        harness_key: key.harness_key.clone(),
        provider_key: key.provider_key.clone(),
        account_key: key.account_key.clone(),
        session_gen: u64::try_from(session_gen).ok()?,
    }))
}

/// Whether `key` at `session_gen` is the exact session `rotation` was recorded from (harness, provider, account and gen).
#[doc(hidden)]
pub fn is_rotation_source(
    tx: &Tx,
    rotation: &RestartRotation,
    key: &crate::harness::pool::SessionKey,
    session_gen: i64,
) -> bool {
    let Some(tag) = session_source_tag(key, session_gen) else {
        return false;
    };
    tx.get::<v1::Artifact>(&rotation.seed_ref)
        .is_some_and(|record| record.source_revision == tag)
}

/// Token budget for a seed so that, with the critical envelope and a worst-case overflow pointer, it
/// always fits the preamble's critical meter and the critical cursor can advance past it.
pub fn seed_budget_tokens() -> usize {
    let tool = "_".repeat(OVERFLOW_TOOL_NAME_BOUND_BYTES);
    let overflow = format!(
        "\n[OVERFLOW] {n} critical, {n} normal more events; read via {tool}/{tool}",
        n = u64::MAX
    );
    MAX_DELTA_PREAMBLE_TOKENS - estimate_tokens(CRITICAL_ENVELOPE_HEAD) - estimate_tokens(&overflow)
}

fn pin_generation(state: &DaemonState, agent_id: &str) -> u64 {
    state
        .get::<v1::Pin>(agent_id)
        .map_or(0, |pin| pin.generation)
}

/// True when `intent`'s turn and pin fences still match the agent's current ones.
fn fences_hold(state: &DaemonState, agent_id: &str, intent: &RotationIntent) -> bool {
    state.internal.agents.get(agent_id).is_some_and(|meta| {
        meta.turn_generation == intent.turn_generation
            && pin_generation(state, agent_id) == intent.pin_generation
    })
}

/// Stopped, held, terminal or recovery-paused agents neither record nor apply rotations; a restart would revive them.
fn rotation_blocked(state: &DaemonState, agent_id: &str, meta: &AgentMeta) -> bool {
    meta.explicit_stop
        || meta.recovery_paused
        || meta.hold.is_some()
        || state.get::<v1::Agent>(agent_id).is_none_or(|agent| {
            matches!(
                agent_state(agent),
                Some(v1::AgentState::Stopped | v1::AgentState::Done | v1::AgentState::Failed)
            )
        })
}

/// The generation the next intent carries (a live Pending intent keeps its own); advisories are one-shot per value.
fn upcoming_gen(intent: Option<&RotationIntent>, live_pending: bool) -> u64 {
    match intent {
        None => 1,
        Some(r) if live_pending => r.rotation_gen,
        Some(r) => r.rotation_gen + 1,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct Sample {
    #[doc(hidden)]
    pub tokens: u64,
    #[doc(hidden)]
    pub session: Option<SampleSession>,
    #[doc(hidden)]
    pub seq: u64,
}

#[derive(Debug, Clone, Default)]
#[doc(hidden)]
pub struct Observation {
    /// Newest sample; a lower seq never replaces it.
    #[doc(hidden)]
    pub latest: Option<Sample>,
    #[doc(hidden)]
    pub written: Option<(u64, Option<SampleSession>)>,
    #[doc(hidden)]
    pub in_flight: bool,
    #[doc(hidden)]
    pub dirty: bool,
}

/// Runs a sink write off the caller's thread; the sinks are called synchronously from the tracker.
/// Outside a runtime the write is dropped rather than run inline: the callback must never block on I/O,
/// and a dropped context sample is re-armed (its slot guard resets `written`) so the next sample retries.
#[doc(hidden)]
pub fn spawn_write<T>(
    what: &'static str,
    write: impl Future<Output = Result<T, Status>> + Send + 'static,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::warn!(
            what,
            "rotation sink called outside a tokio runtime; sample dropped"
        );
        return;
    };
    handle.spawn(async move {
        if let Err(status) = write.await {
            tracing::warn!(what, %status, "rotation sink write failed");
        }
    });
}

/// What one persisted observation decided, for callers and tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ObserveOutcome {
    pub advised_gen: Option<u64>,
    pub recorded: Option<RotationIntent>,
}

/// Full identity of the agent's live (non-closed) session row; `None` without exactly one.
pub fn live_session(tx: &Tx, agent_id: &str) -> Option<SampleSession> {
    let handle = crate::harness::session_store::live_session(tx, agent_id).ok()??;
    Some(SampleSession {
        harness_key: handle.key.harness_key,
        provider_key: handle.key.provider_key,
        account_key: handle.key.account_key,
        session_gen: u64::try_from(handle.session_gen).ok()?,
    })
}

/// The turn and pin generations an armed intent is fenced on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fence {
    turn_generation: u64,
    pin_generation: u64,
}

impl Fence {
    fn of(intent: &RotationIntent) -> Self {
        Self {
            turn_generation: intent.turn_generation,
            pin_generation: intent.pin_generation,
        }
    }
}

/// The sink's path: stores `last_context_tokens` and writes the advisory, but never arms an intent; a sample
/// carries no turn, so arming happens only in `arm_on_settle_in_tx`.
pub fn observe_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    tokens: u64,
    session: Option<&SampleSession>,
) -> Result<ObserveOutcome, Rejection> {
    observe(tx, agent_id, tokens, session, None)
}

/// Test seam that arms on whatever turn and pin are current; production arms only through `arm_on_settle_in_tx`.
pub fn arm_rotation_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    tokens: u64,
    session: Option<&SampleSession>,
) -> Result<ObserveOutcome, Rejection> {
    let fence = tx.internal_ref().agents.get(agent_id).map(|meta| Fence {
        turn_generation: meta.turn_generation,
        pin_generation: pin_generation(tx.state(), agent_id),
    });
    observe(tx, agent_id, tokens, session, fence)
}

/// For leads and sub-coordinators, evaluates the thresholds only for a sample whose full session identity is the
/// live session, so a queued sample of any other session never advises or arms. Every gate is checked before the
/// first write, so a refused arm never fails the caller's transaction.
pub(crate) fn observe(
    tx: &mut Tx,
    agent_id: &str,
    tokens: u64,
    session: Option<&SampleSession>,
    arm: Option<Fence>,
) -> Result<ObserveOutcome, Rejection> {
    let Some(meta) = tx.internal_ref().agents.get(agent_id).cloned() else {
        return Ok(ObserveOutcome::default());
    };
    let role = tx
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| CanonicalRole::parse(&agent.role_key));
    if meta.last_context_tokens != tokens
        && let Some(meta) = tx.internal().agents.get_mut(agent_id)
    {
        meta.last_context_tokens = tokens;
    }
    let mut outcome = ObserveOutcome::default();
    if !role.is_some_and(rotates)
        || tokens < ROTATION_ADVISORY_TOKENS
        || rotation_blocked(tx.state(), agent_id, &meta)
    {
        return Ok(outcome);
    }
    let Some(source) =
        session.and_then(|sample| live_session(tx, agent_id).filter(|live| live == sample))
    else {
        return Ok(outcome);
    };
    let tag = source_tag(&source);
    let latest = meta.rotation.as_ref();
    let from_this_session =
        latest.is_some_and(|r| intent_source(tx.state(), r) == Some(tag.as_str()));
    if from_this_session && latest.is_some_and(|r| r.state.is_closed()) {
        return Ok(outcome);
    }
    let cap = hard_cap(tx.state(), agent_id);
    // A Pending intent of this session is refreshed in place, so its generation, seed id and advisory carry over.
    let refreshable =
        from_this_session && latest.is_some_and(|r| r.state == RotationState::Pending);
    let rotation_gen = upcoming_gen(latest, refreshable);
    let arm = arm
        .filter(|_| tokens >= cap)
        .filter(|fence| !(refreshable && latest.is_some_and(|r| Fence::of(r) == *fence)));
    let seed = match arm {
        Some(_) => match render_seed(tx, &meta.mission_id, agent_id, rotation_gen) {
            Ok(seed) => Some(seed),
            Err(rejection) => {
                tracing::warn!(agent_id, ?rejection, "rotation seed unreadable; not arming");
                None
            }
        },
        None => None,
    };
    if write_rotation_advisory(tx, agent_id, rotation_gen, tokens, cap)? {
        outcome.advised_gen = Some(rotation_gen);
    }
    if let (Some(fence), Some(seed)) = (arm, seed) {
        let intent = RotationIntent {
            rotation_gen,
            target_session_gen: source.session_gen + 1,
            seed_ref: Some(seed_record_id(agent_id, rotation_gen)),
            observed_tokens: tokens,
            turn_generation: fence.turn_generation,
            pin_generation: fence.pin_generation,
            state: RotationState::Pending,
        };
        record_rotation_intent(tx, agent_id, &intent, &source, seed);
        outcome.recorded = Some(intent);
    }
    Ok(outcome)
}

/// Writes the one-shot normal-stream advisory for `rotation_gen` into the agent's own thread.
fn write_rotation_advisory(
    tx: &mut Tx,
    agent_id: &str,
    rotation_gen: u64,
    tokens: u64,
    cap: u64,
) -> Result<bool, Rejection> {
    let marker_id =
        format!("{ADVISORY_MARKER_PREFIX}{ROTATION_ADVISORY_KIND}:{agent_id}:{rotation_gen}");
    let written = tx.transcripts().contains(&marker_id);
    if written.map_err(crate::transcript::unreadable)? {
        return Ok(false);
    }
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(false);
    };
    let turn_id = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .map(|meta| meta.turn_id.clone())
        .unwrap_or_default();
    let ordinal = next_ordinal(tx, &agent.thread_id)?;
    tx.put(v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &marker_id, 1)),
        thread_id: agent.thread_id,
        turn_id,
        wave_id: agent.wave_id.unwrap_or_default(),
        ordinal,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
            marker_id: marker_id.clone(),
            label: format!(
                "Advisory: context pressure: {}k tokens used of this route's {}k working limit. Record your locked decisions and open criteria with scope_manage now, so the work can continue from that ledger.",
                tokens / 1_000,
                cap / 1_000
            ),
        })),
        attachments: Vec::new(),
        citations: Vec::new(),
    });
    Ok(true)
}

/// Stores `intent` and its seed record from the already validated live `source` session; a refresh rewrites the
/// same record at the next revision. The record carries the source identity that the apply pre-check re-checks.
fn record_rotation_intent(
    tx: &mut Tx,
    agent_id: &str,
    intent: &RotationIntent,
    source: &SampleSession,
    seed: String,
) {
    let record_id = seed_record_id(agent_id, intent.rotation_gen);
    let chunk_id = format!("{record_id}/0");
    let revision = |r: Option<&v1::Ref>| r.map_or(0, |r| r.revision) + 1;
    let artifact_rev = revision(
        tx.get::<v1::Artifact>(&record_id)
            .and_then(|a| a.r#ref.as_ref()),
    );
    let chunk_rev = revision(
        tx.get::<v1::Chunk>(&chunk_id)
            .and_then(|c| c.r#ref.as_ref()),
    );
    let digest = hex::encode(Sha256::digest(seed.as_bytes()));
    tx.put(v1::Artifact {
        r#ref: Some(tx.make_ref("artifacts", &record_id, artifact_rev)),
        source_revision: source_tag(source),
        digest: digest.clone(),
        media_type: "text/markdown".into(),
        size_bytes: seed.len() as u64,
        author_id: agent_id.to_owned(),
    });
    tx.put(v1::Chunk {
        r#ref: Some(tx.make_ref("chunks", &chunk_id, chunk_rev)),
        ordinal: 0,
        digest,
        data: seed.into_bytes(),
    });
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.rotation = Some(intent.clone());
    }
}

fn load_scope(
    tx: &Tx,
    mission_id: &str,
    agent_id: &str,
) -> Result<Option<v1::LeadScope>, Rejection> {
    let body: Option<Vec<u8>> = tx
        .sql
        .query_row(
            "SELECT body FROM scope_ledgers WHERE mission_id = ?1 AND agent_id = ?2",
            params![mission_id, agent_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_failed)?;
    body.map(|bytes| {
        v1::LeadScope::decode(bytes.as_slice()).map_err(|_| issue(IssueCode::InvalidArgument))
    })
    .transpose()
}

/// Seed text (objective, locked decisions, open criteria) within `seed_budget_tokens`, else a pointer.
pub(crate) fn render_seed(
    tx: &Tx,
    mission_id: &str,
    agent_id: &str,
    rotation_gen: u64,
) -> Result<String, Rejection> {
    Ok(seed_text(
        rotation_gen,
        load_scope(tx, mission_id, agent_id)?.as_ref(),
    ))
}

fn seed_text(rotation_gen: u64, scope: Option<&v1::LeadScope>) -> String {
    let header = format!(
        "Rotation seed (gen {rotation_gen}): this is a fresh session after a context rotation; your agent, children, waves and locks are unchanged."
    );
    let pointer =
        format!("{header}\nReload your scope with scope_manage(action=\"get\") before continuing.");
    let Some(scope) = scope else {
        return pointer;
    };
    let mut seed = format!("{header}\nObjective: {}", scope.objective);
    if !scope.locked_decisions.is_empty() {
        seed.push_str("\nLocked decisions:");
        for decision in &scope.locked_decisions {
            seed.push_str("\n- ");
            seed.push_str(&decision.text);
        }
    }
    let open: Vec<_> = scope
        .criteria
        .iter()
        .filter(|c| c.state.unwrap_or_default() == v1::ScopeCriterionState::Open as i32)
        .collect();
    if !open.is_empty() {
        seed.push_str("\nOpen criteria:");
        for criterion in open {
            seed.push_str(&format!("\n- {}: {}", criterion.id, criterion.description));
        }
    }
    if estimate_tokens(&seed) > seed_budget_tokens() {
        pointer
    } else {
        seed
    }
}

/// Critical preamble line for a `rotation_seed:<gen>` transcript marker.
pub fn seed_line(state: &DaemonState, item: &v1::TranscriptItem) -> Option<String> {
    let Some(v1::transcript_item::Body::Marker(marker)) = &item.body else {
        return None;
    };
    let rotation_gen: u64 = marker.label.strip_prefix(SEED_LABEL_PREFIX)?.parse().ok()?;
    let (agent_id, marker_gen) = marker
        .marker_id
        .strip_prefix(SEED_LABEL_PREFIX)?
        .rsplit_once(':')?;
    if marker_gen.parse::<u64>().ok()? != rotation_gen {
        return None;
    }
    let record_id = seed_record_id(agent_id, rotation_gen);
    let chunk = state.get::<v1::Chunk>(&format!("{record_id}/0"))?;
    String::from_utf8(chunk.data.clone()).ok()
}

/// What the read-only apply pre-check found.
enum ApplyReady {
    Closed,
    Ready(RestartRotation),
}

/// Outbox kinds whose queued work a rotation restart would cancel or race.
const QUEUED_WORK_KINDS: [&str; 3] = [
    crate::mission::OUTBOX_KIND_SEND,
    crate::mission::OUTBOX_KIND_STEER,
    crate::mission::OUTBOX_KIND_RESTART_AGENT,
];

/// True while a Send, Steer or Restart for the agent is not done, whether written or still staged in this tx
/// (such as a wake the same settle queued); a rotation restart would close it unexecuted.
fn queued_work(tx: &Tx, agent_id: &str) -> Result<bool, Rejection> {
    if tx.has_staged_outbox_for(("agents", agent_id), &QUEUED_WORK_KINDS) {
        return Ok(true);
    }
    let queued: i64 = tx
        .sql
        .query_row(
            "SELECT COUNT(*) FROM outbox WHERE target_kind = 'agents' AND target_id = ?1 AND state != 'done'
             AND kind IN (?2, ?3, ?4)",
            params![
                agent_id,
                QUEUED_WORK_KINDS[0],
                QUEUED_WORK_KINDS[1],
                QUEUED_WORK_KINDS[2]
            ],
            |row| row.get(0),
        )
        .map_err(sql_failed)?;
    Ok(queued > 0)
}

/// Every gate `apply_rotation_in_tx` and `restart_in_tx` enforce, checked without writing, so a refusal never
/// fails the enclosing (settle) transaction.
fn apply_precheck(tx: &Tx, agent_id: &str, rotation_gen: u64) -> Result<ApplyReady, Rejection> {
    let meta = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .ok_or_else(not_found)?;
    let intent = meta.rotation.as_ref().ok_or_else(not_found)?;
    if intent.rotation_gen != rotation_gen {
        return Err(issue(IssueCode::StaleTurn));
    }
    if intent.state.is_closed() {
        return Ok(ApplyReady::Closed);
    }
    if rotation_blocked(tx.state(), agent_id, meta) {
        return Err(issue(IssueCode::GateBlocked));
    }
    let source = intent_source(tx.state(), intent).ok_or_else(not_found)?;
    let live = live_session(tx, agent_id).map(|live| source_tag(&live));
    if !fences_hold(tx.state(), agent_id, intent) || live.as_deref() != Some(source) {
        return Err(issue(IssueCode::StaleTurn));
    }
    let held = crate::harness::session_store::live_session(tx, agent_id)
        .map_err(|_| issue(IssueCode::GateBlocked))?
        .is_some_and(|handle| handle.state == HandleState::RecoveryHold);
    if !meta.turn_settled
        || meta.active_attempt.is_some()
        || held
        || resume_fence(tx, agent_id).is_some()
        || queued_work(tx, agent_id)?
    {
        return Err(issue(IssueCode::GateBlocked));
    }
    restart_rotation(intent, 0)
        .map(ApplyReady::Ready)
        .ok_or_else(not_found)
}

/// The restart envelope for `intent`; the first enqueue passes `retry = 0`, L4a's one allowed re-enqueue `1`.
pub fn restart_rotation(intent: &RotationIntent, retry: u32) -> Option<RestartRotation> {
    Some(RestartRotation {
        rotation_gen: intent.rotation_gen,
        target_session_gen: intent.target_session_gen,
        seed_ref: intent.seed_ref.clone()?,
        retry,
    })
}

/// Applies the matching Pending intent: COMPACT restart plus a pointer-only seed marker; Applied replays no-op.
pub fn apply_rotation_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    rotation_gen: u64,
) -> Result<bool, Rejection> {
    match apply_precheck(tx, agent_id, rotation_gen)? {
        ApplyReady::Closed => Ok(false),
        ApplyReady::Ready(restart) => apply_ready(tx, agent_id, restart).map(|()| true),
    }
}

/// The apply's writes, after `apply_precheck` passed in the same transaction.
fn apply_ready(tx: &mut Tx, agent_id: &str, restart: RestartRotation) -> Result<(), Rejection> {
    let rotation_gen = restart.rotation_gen;
    restart_in_tx(
        tx,
        agent_id.to_owned(),
        v1::ContextPolicy::Compact,
        Some(restart),
        None,
    )?;
    let agent = tx
        .get::<v1::Agent>(agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    let turn_id = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .map(|meta| meta.turn_id.clone())
        .unwrap_or_default();
    let item_id = format!("rotation-seed-marker:{agent_id}:{rotation_gen}");
    let ordinal = next_ordinal(tx, &agent.thread_id)?;
    tx.put(v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &item_id, 1)),
        thread_id: agent.thread_id,
        turn_id,
        wave_id: agent.wave_id.unwrap_or_default(),
        ordinal,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
            marker_id: seed_marker_id(agent_id, rotation_gen),
            label: format!("{SEED_LABEL_PREFIX}{rotation_gen}"),
        })),
        attachments: Vec::new(),
        citations: Vec::new(),
    });
    if let Some(rotation) = tx
        .internal()
        .agents
        .get_mut(agent_id)
        .and_then(|meta| meta.rotation.as_mut())
    {
        rotation.state = RotationState::Applied;
    }
    Ok(())
}

/// What `try_apply_in_tx` did with the matching intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied,
    AlreadyClosed,
    /// A read-only pre-check refused the apply; the settle and the Pending intent are kept.
    Deferred,
}

/// True when `settled` is still the agent's settled turn on its reservation pin and `session` is the attempt's own.
fn settled_attempt_current(
    state: &DaemonState,
    agent_id: &str,
    settled: &ActiveAttempt,
    session: &SampleSession,
) -> bool {
    let own_session = session.harness_key == settled.key.harness_key
        && session.provider_key == settled.key.provider_key
        && session.account_key == settled.key.account_key
        && i64::try_from(session.session_gen).is_ok_and(|gen_| gen_ == settled.session_gen);
    own_session
        && pin_generation(state, agent_id) == settled.pin_generation
        && state.internal.agents.get(agent_id).is_some_and(|meta| {
            meta.turn_settled
                && meta.turn_id == settled.turn_id
                && meta.turn_generation == settled.turn_generation
        })
}

/// Arms a fenced Pending intent inside the settle tx from the settled attempt and its own usage `sample`, then
/// tries to apply it there. `settled.pin_generation` is the pin captured at reservation, so a route change
/// committed by the settle never arms the new pin. A refused arm or apply writes nothing and never fails the settle.
pub fn arm_on_settle_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    settled: &ActiveAttempt,
    sample: Option<&UsageSample>,
) -> Result<Option<RotationIntent>, Rejection> {
    let Some((tokens, session)) =
        sample.and_then(|sample| Some((sample.context_tokens, sample.session.as_ref()?)))
    else {
        return Ok(None);
    };
    if !settled_attempt_current(tx.state(), agent_id, settled, session) {
        return Ok(None);
    }
    let fence = Fence {
        turn_generation: settled.turn_generation,
        pin_generation: settled.pin_generation,
    };
    // Only a settle that armed or refreshed the intent applies it; a replayed settle is a no-op, and maintenance retries.
    let Some(armed) = observe(tx, agent_id, tokens, Some(session), Some(fence))?.recorded else {
        return Ok(None);
    };
    try_apply_in_tx(tx, agent_id, armed.rotation_gen)?;
    Ok(tx
        .internal_ref()
        .agents
        .get(agent_id)
        .and_then(|meta| meta.rotation.clone()))
}

/// Applies the matching intent once the read-only pre-check passes; a refusal is `Deferred`, writes nothing and
/// keeps the Pending intent for a later settle or `recover_pending`.
pub fn try_apply_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    rotation_gen: u64,
) -> Result<ApplyOutcome, Rejection> {
    match apply_precheck(tx, agent_id, rotation_gen) {
        Ok(ApplyReady::Closed) => Ok(ApplyOutcome::AlreadyClosed),
        Ok(ApplyReady::Ready(restart)) => {
            apply_ready(tx, agent_id, restart)?;
            Ok(ApplyOutcome::Applied)
        }
        Err(rejection) => {
            tracing::debug!(
                agent_id,
                rotation_gen,
                ?rejection,
                "rotation apply deferred"
            );
            Ok(ApplyOutcome::Deferred)
        }
    }
}

/// Closes an Applied intent whose restart was proven never to execute within its retry cap (T10, L4a); true
/// when this call closed it.
pub fn abandon_in_tx(tx: &mut Tx, agent_id: &str, rotation_gen: u64) -> bool {
    let Some(intent) = tx
        .internal()
        .agents
        .get_mut(agent_id)
        .and_then(|meta| meta.rotation.as_mut())
        .filter(|intent| {
            intent.rotation_gen == rotation_gen && intent.state == RotationState::Applied
        })
    else {
        return false;
    };
    intent.state = RotationState::Abandoned;
    true
}

fn sql_failed(err: rusqlite::Error) -> Rejection {
    tracing::error!(%err, "rotation sql failed");
    issue(IssueCode::Unsupported)
}

/// Upserts one `lead_direct_work_counters` crossing.
#[doc(hidden)]
pub fn record_direct_work_in_tx(
    tx: &mut Tx,
    nudge: &LeadDelegationNudge,
    counts: DirectWorkCounts,
) -> Result<(), Rejection> {
    let Some(mission_id) = tx
        .internal_ref()
        .agents
        .get(&nudge.agent_id)
        .map(|meta| meta.mission_id.clone())
    else {
        return Ok(());
    };
    tx.sql
        .execute(
            "INSERT INTO lead_direct_work_counters (agent_id, mission_id, threshold, crossings, edited_files, changed_loc, last_crossed_at)
             VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6)
             ON CONFLICT (agent_id, threshold) DO UPDATE SET
               crossings = crossings + 1, mission_id = excluded.mission_id, edited_files = excluded.edited_files,
               changed_loc = excluded.changed_loc, last_crossed_at = excluded.last_crossed_at",
            params![
                nudge.agent_id,
                mission_id,
                nudge.threshold.as_str(),
                i64::try_from(counts.edited_files).unwrap_or(i64::MAX),
                i64::try_from(counts.changed_loc).unwrap_or(i64::MAX),
                tx.now.to_rfc3339()
            ],
        )
        .map_err(sql_failed)?;
    Ok(())
}
