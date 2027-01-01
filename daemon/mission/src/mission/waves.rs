//! Wave membership, sealing and the once-per-generation barrier that wakes the parent.

use akort_proto::v1;
use akort_proto::v1::{AgentState, IssueCode};
use rusqlite::OptionalExtension;
use sha2::Digest;

use super::completion::{self, Cause};
use super::{
    AgentOutboxPayload, OUTBOX_KIND_SEND, bump, child_results, delivery, encode_intent,
    pause_phase, start_gate,
};
use crate::clock::ts;
use crate::error::{Rejection, invalid, issue, not_found, revision_conflict};
use crate::state::{SystemWake, TerminalResult, WaveMeta, agent_state, ref_id};
use crate::storage::{Accepted, Decision, Tx};

const RESULTS_CHUNK_BYTES: usize = 64 * 1024;

/// A wave placement must name an open wave opened under the spawning parent, at the expected generation.
pub(crate) fn validate_placement(
    tx: &Tx,
    request: &v1::SpawnRequest,
) -> Result<(), crate::error::Rejection> {
    let Some(wave_id) = &request.wave_id else {
        return Ok(());
    };
    let wave = tx.get::<v1::Wave>(wave_id).ok_or_else(not_found)?;
    if wave.parent_id != request.parent_id {
        return Err(issue(IssueCode::PermissionDenied));
    }
    if request
        .expected_wave_generation
        .is_some_and(|expected| expected != wave.generation)
    {
        return Err(revision_conflict(wave.generation));
    }
    if wave.sealed || at_capacity(tx.internal_ref().wave_meta.get(wave_id)) {
        return Err(issue(IssueCode::GateBlocked));
    }
    Ok(())
}

fn at_capacity(meta: Option<&WaveMeta>) -> bool {
    meta.is_some_and(|m| m.expected_count.is_some_and(|n| m.member_count >= n))
}

/// `OpenWave`: a fresh UUIDv7 wave under the caller or a descendant, armed when `expected_count` is set.
/// An empty `wave_id` is minted here so a replayed request stays byte-identical.
pub fn open_wave(tx: &mut Tx, request: &v1::OpenWaveRequest) -> Decision {
    let minted = request.wave_id.is_empty().then(|| {
        let at = uuid::Timestamp::from_unix(
            uuid::NoContext,
            tx.now.timestamp().max(0) as u64,
            tx.now.timestamp_subsec_nanos(),
        );
        uuid::Uuid::new_v7(at).to_string()
    });
    let wave_id = minted.as_deref().unwrap_or(&request.wave_id);
    let is_v7 = uuid::Uuid::parse_str(wave_id).is_ok_and(|id| id.get_version_num() == 7);
    if !is_v7 || request.expected_count == Some(0) {
        return Err(invalid());
    }
    if tx.get::<v1::Wave>(wave_id).is_some() || tx.internal_ref().wave_meta.contains_key(wave_id) {
        return Err(issue(IssueCode::RevisionConflict));
    }
    let rule = optional_enum::<v1::WaveRule>(request.rule)?.unwrap_or(v1::WaveRule::All);
    let policy = optional_enum::<v1::WaveFailurePolicy>(request.failure_policy)?
        .unwrap_or(v1::WaveFailurePolicy::FailFast);
    if tx.get::<v1::Agent>(&request.parent_id).is_none() {
        return Err(not_found());
    }
    let caller_is_agent = tx.get::<v1::Agent>(tx.actor).is_some();
    if caller_is_agent
        && !crate::authz::is_same_or_descendant(tx.state(), tx.actor, &request.parent_id)
    {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let wave = v1::Wave {
        r#ref: Some(tx.make_ref("waves", wave_id, 1)),
        parent_id: request.parent_id.clone(),
        generation: 1,
        rule: Some(rule as i32),
        members_ref: Some(tx.make_ref("wave_members", wave_id, 1)),
        finished_count: 0,
        required_count: request.expected_count.unwrap_or_default(),
        wake_receipt: None,
        sealed: false,
        failure_policy: Some(policy as i32),
    };
    let result = wave.r#ref.clone();
    tx.put(wave);
    tx.internal().wave_meta.insert(
        wave_id.to_owned(),
        WaveMeta {
            armed: request.expected_count.is_some(),
            expected_count: request.expected_count,
            ..Default::default()
        },
    );
    Ok(Accepted::completed(1, result))
}

fn optional_enum<E: TryFrom<i32>>(raw: Option<i32>) -> Result<Option<E>, Rejection> {
    raw.map(|v| E::try_from(v).map_err(|_| invalid()))
        .transpose()
}

/// `SealWave`: CAS on `expected_generation`, fixes `required_count` and evaluates the barrier.
pub fn seal_wave(tx: &mut Tx, request: &v1::SealWaveRequest) -> Decision {
    let wave = tx
        .get::<v1::Wave>(&request.wave_id)
        .cloned()
        .ok_or_else(not_found)?;
    if wave.generation != request.expected_generation {
        return Err(revision_conflict(wave.generation));
    }
    if wave.sealed {
        return Err(issue(IssueCode::GateBlocked));
    }
    let member_count = tx
        .internal_ref()
        .wave_meta
        .get(&request.wave_id)
        .map_or(0, |m| m.member_count);
    if member_count == 0 {
        return Err(invalid());
    }
    let sealed = seal(tx, wave, member_count);
    evaluate_barrier(tx, &request.wave_id)?;
    Ok(Accepted::completed(sealed.generation, sealed.r#ref))
}

/// Locks `required_count`, arms and bumps the generation; the caller evaluates the barrier.
fn seal(tx: &mut Tx, mut wave: v1::Wave, required_count: u64) -> v1::Wave {
    let wave_id = ref_id(&wave.r#ref);
    wave.required_count = required_count;
    wave.sealed = true;
    wave.generation += 1;
    bump(&mut wave.r#ref);
    tx.put(wave.clone());
    tx.internal().wave_meta.entry(wave_id).or_default().armed = true;
    wave
}

/// `completion::finish` hook on Done/Failed/Stopped: evaluates the member's wave barrier.
pub fn on_member_terminal(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let Some(wave_id) = tx
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| agent.wave_id.clone())
    else {
        return Ok(());
    };
    evaluate_barrier(tx, &wave_id)
}

/// `completion::reopen` hook: an unfired wave counts the member as unfinished again.
pub(super) fn on_member_reopened(tx: &mut Tx, agent_id: &str) {
    let wave_id = tx
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| agent.wave_id.clone());
    let wave = wave_id.and_then(|wave_id| tx.get::<v1::Wave>(&wave_id).cloned());
    if let Some(mut wave) = wave.filter(|wave| wave.wake_receipt.is_none()) {
        let members = wave_members(tx, &ref_id(&wave.r#ref));
        recount_finished(tx, &mut wave, &members);
    }
}

/// Whether the agent's results still wait for its wave to fire.
pub(super) fn awaits_barrier(tx: &Tx, agent_id: &str) -> bool {
    tx.get::<v1::Agent>(agent_id)
        .and_then(|agent| tx.get::<v1::Wave>(agent.wave_id.as_ref()?))
        .is_some_and(|wave| wave.wake_receipt.is_none())
}

/// Seals the open waves of a `parent` whose turn, or which itself, ended; an empty one blocks nobody and stays open.
pub(super) fn seal_own_waves(tx: &mut Tx, parent: &str) -> Result<(), Rejection> {
    for wave_id in parent_waves(tx, parent) {
        let meta = tx.internal_ref().wave_meta.get(&wave_id);
        let member_count = meta.map_or(0, |meta| meta.member_count);
        let open = |wave: &v1::Wave| !wave.sealed && wave.wake_receipt.is_none();
        let wave = tx.get::<v1::Wave>(&wave_id).cloned().filter(open);
        let Some(wave) = wave.filter(|_| member_count > 0) else {
            continue;
        };
        tracing::warn!(%parent, %wave_id, member_count, expected = wave.required_count, "a parent's turn, or the parent itself, ended with a wave unsealed; sealed at its real size");
        seal(tx, wave, member_count);
        evaluate_barrier(tx, &wave_id)?;
    }
    Ok(())
}

/// Resume hook: re-evaluates a parent's sealed waves, then wakes it for any held inbox.
pub fn on_parent_resumed(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    if !wake_deliverable(tx, agent_id) {
        return Ok(());
    }
    if is_parent(tx, agent_id) {
        for wave_id in parent_waves(tx, agent_id) {
            evaluate_barrier(tx, &wave_id)?;
        }
    }
    wake_if_idle(tx, agent_id)
}

fn is_parent(tx: &Tx, agent_id: &str) -> bool {
    tx.get::<v1::Agent>(agent_id)
        .is_some_and(|agent| agent.child_count > 0)
}

fn parent_waves(tx: &Tx, parent: &str) -> Vec<String> {
    tx.rows::<v1::Wave>()
        .iter()
        .filter(|(_, wave)| wave.parent_id == parent)
        .map(|(id, _)| id.clone())
        .collect()
}

/// Spawn-tx hook: the only `member_count` writer; auto-seals at `expected_count`, rejects over capacity.
pub fn on_member_spawned(tx: &mut Tx, wave_id: &str, _agent_id: &str) -> Result<(), Rejection> {
    let wave = tx.get::<v1::Wave>(wave_id).cloned().ok_or_else(not_found)?;
    let meta = tx
        .internal_ref()
        .wave_meta
        .get(wave_id)
        .cloned()
        .unwrap_or_default();
    if wave.sealed || meta.retired || at_capacity(Some(&meta)) {
        return Err(issue(IssueCode::GateBlocked));
    }
    let member_count = meta.member_count + 1;
    tx.internal()
        .wave_meta
        .entry(wave_id.to_owned())
        .or_default()
        .member_count = member_count;
    if meta.armed && meta.expected_count == Some(member_count) {
        seal(tx, wave, member_count);
        evaluate_barrier(tx, wave_id)?;
    }
    Ok(())
}

struct MemberResult {
    state: Option<AgentState>,
    excused: bool,
}

fn recount_finished(tx: &mut Tx, wave: &mut v1::Wave, members: &[MemberResult]) {
    let finished = members.iter().filter(|m| is_terminal(m.state)).count() as u64;
    if finished != wave.finished_count {
        wave.finished_count = finished;
        bump(&mut wave.r#ref);
        tx.put(wave.clone());
    }
}

/// Fires a sealed wave's barrier at most once per `(parent, wave, generation)` under its failure policy.
fn evaluate_barrier(tx: &mut Tx, wave_id: &str) -> Result<(), Rejection> {
    let Some(mut wave) = tx.get::<v1::Wave>(wave_id).cloned() else {
        return Ok(());
    };
    let members = wave_members(tx, wave_id);
    recount_finished(tx, &mut wave, &members);
    if !wave.sealed || wave.wake_receipt.is_some() {
        return Ok(());
    }
    let Some(outcome) = barrier_outcome(&wave, &members) else {
        return Ok(());
    };
    // Agents are never deleted, so a missing parent is corrupt state, not a parked wake.
    tx.get::<v1::Agent>(&wave.parent_id).ok_or_else(not_found)?;
    let results = child_results::consume_for_barrier(tx, wave_id)?;
    let results_ref = write_child_results(tx, &wave, outcome, &results);
    let receipt = v1::Receipt {
        client_request_id: format!("wave-wake:{wave_id}:{}", wave.generation),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        revision: wave.generation,
        result: Some(results_ref.clone()),
        ..Default::default()
    };
    wave.wake_receipt = Some(receipt);
    bump(&mut wave.r#ref);
    tx.put(wave.clone());
    let parent = wave.parent_id.clone();
    tx.internal()
        .wave_meta
        .entry(wave_id.to_owned())
        .or_default()
        .retired = true;
    if results.is_empty() {
        // The parent stopped every member itself: nothing to tell it, but its queue may have waited for the wave.
        wake_if_idle(tx, &parent)?;
    } else {
        let headline = format!(
            "Wave {wave_id} finished (generation {}): {outcome}. Its results follow (artifact {}).",
            wave.generation, results_ref.id
        );
        let text = child_results::notice::of_wave(tx, &parent, &headline, &results)?;
        let key = format!("wave_wake:{wave_id}:{}", wave.generation);
        enqueue_system_wake(tx, &parent, &key, text, Some(results_ref))?;
        super::control::nudge_unmet(tx, &parent)?;
    }
    let severity = if outcome == "satisfied" {
        v1::ActivitySeverity::Success
    } else {
        v1::ActivitySeverity::Warning
    };
    let mut draft =
        akort_daemon_kernel::activity::ActivityDraft::new(v1::ActivityKind::WaveFinished, severity);
    draft.agent_id = Some(parent);
    draft.subject = wave.r#ref;
    draft.detail = outcome;
    tx.record_activity(draft);
    Ok(())
}

pub(super) fn is_terminal(state: Option<AgentState>) -> bool {
    matches!(
        state,
        Some(AgentState::Done | AgentState::Failed | AgentState::Stopped)
    )
}

/// `None` keeps waiting; otherwise the outcome label recorded with the child results.
fn barrier_outcome(wave: &v1::Wave, members: &[MemberResult]) -> Option<&'static str> {
    let rule = wave
        .rule
        .and_then(|r| v1::WaveRule::try_from(r).ok())
        .unwrap_or(v1::WaveRule::All);
    let policy = wave
        .failure_policy
        .and_then(|p| v1::WaveFailurePolicy::try_from(p).ok())
        .unwrap_or(v1::WaveFailurePolicy::FailFast);
    let required = wave.required_count.max(1);
    let threshold = match rule {
        v1::WaveRule::All => required,
        v1::WaveRule::Any => 1,
        v1::WaveRule::Quorum => required / 2 + 1,
    };
    let count =
        |pred: &dyn Fn(&MemberResult) -> bool| members.iter().filter(|m| pred(m)).count() as u64;
    let done = count(&|m| m.state == Some(AgentState::Done));
    let failed = count(&|m| m.state == Some(AgentState::Failed));
    let unexcused =
        count(&|m| matches!(m.state, Some(AgentState::Failed | AgentState::Stopped)) && !m.excused);
    let all_terminal =
        members.len() as u64 >= required && members.iter().all(|m| is_terminal(m.state));
    match policy {
        v1::WaveFailurePolicy::FailFast if failed > 0 => Some("failed_fast"),
        v1::WaveFailurePolicy::FailFast if done >= threshold => Some("satisfied"),
        v1::WaveFailurePolicy::FailFast => all_terminal.then_some("unsatisfied"),
        _ if !all_terminal => None,
        v1::WaveFailurePolicy::RequireExcuse if unexcused > 0 => Some("excuse_required"),
        _ if done >= threshold => Some("satisfied"),
        _ => Some("unsatisfied"),
    }
}

/// The state of every member; an explicit stop counts as an excuse.
fn wave_members(tx: &Tx, wave_id: &str) -> Vec<MemberResult> {
    tx.rows::<v1::Agent>()
        .iter()
        .filter(|(_, agent)| agent.wave_id.as_deref() == Some(wave_id))
        .map(|(id, agent)| {
            let meta = tx.internal_ref().agents.get(id);
            MemberResult {
                state: agent_state(agent),
                excused: agent_state(agent) == Some(AgentState::Stopped)
                    && meta.is_some_and(|m| m.explicit_stop),
            }
        })
        .collect()
}

/// Keeps every consumed result, text included, as one JSON artifact.
fn write_child_results(
    tx: &mut Tx,
    wave: &v1::Wave,
    outcome: &str,
    results: &[(String, TerminalResult)],
) -> v1::Ref {
    let wave_id = ref_id(&wave.r#ref);
    let entry = |(agent_id, result): &(String, TerminalResult)| {
        let agent = tx.get::<v1::Agent>(agent_id);
        serde_json::json!({
            "agent_id": agent_id,
            "seq": result.seq,
            "state": AgentState::try_from(result.state).ok().map(|s| s.as_str_name()),
            "reason": result.reason,
            "text": child_results::stored_text(tx, result),
            "result_ref": {
                "thread_id": agent.map(|agent| agent.thread_id.as_str()),
                "turn_id": result.turn_id,
            },
        })
    };
    let body = serde_json::json!({
        "wave_id": wave_id,
        "generation": wave.generation,
        "outcome": outcome,
        "members": results.iter().map(entry).collect::<Vec<_>>(),
    });
    let bytes = body.to_string().into_bytes();
    let artifact_id = format!("wave-results-{wave_id}-{}", wave.generation);
    let source = format!("wave:{wave_id}:{}", wave.generation);
    put_artifact(
        tx,
        &artifact_id,
        source,
        "application/json",
        &wave.parent_id,
        &bytes,
    )
}

/// Stores `bytes` as an artifact with its chunks.
pub(super) fn put_artifact(
    tx: &mut Tx,
    artifact_id: &str,
    source_revision: String,
    media_type: &str,
    author_id: &str,
    bytes: &[u8],
) -> v1::Ref {
    let artifact_ref = tx.make_ref("artifacts", artifact_id, 1);
    tx.put(v1::Artifact {
        r#ref: Some(artifact_ref.clone()),
        source_revision,
        digest: sha256_prefixed(bytes),
        media_type: media_type.to_owned(),
        size_bytes: bytes.len() as u64,
        author_id: author_id.to_owned(),
    });
    for (ordinal, slice) in bytes.chunks(RESULTS_CHUNK_BYTES).enumerate() {
        tx.put(v1::Chunk {
            r#ref: Some(tx.make_ref("chunks", &format!("{artifact_id}/{ordinal}"), 1)),
            ordinal: ordinal as u64,
            data: slice.to_vec(),
            digest: sha256_prefixed(slice),
        });
    }
    artifact_ref
}

fn sha256_prefixed(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

/// A Stopped, Done, Failed or stopping agent, or one in a paused mission, holds its inbox until resume.
pub(crate) fn wake_deliverable(tx: &Tx, agent_id: &str) -> bool {
    let Some(agent) = tx.get::<v1::Agent>(agent_id) else {
        return false;
    };
    let stopping = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .is_some_and(|meta| meta.explicit_stop);
    if stopping || is_terminal(agent_state(agent)) {
        return false;
    }
    let mission_id = super::mission_of_agent(tx.state(), agent_id).unwrap_or_default();
    tx.get::<v1::Mission>(&mission_id)
        .is_none_or(|mission| pause_phase(mission) == v1::PausePhase::Live)
}

/// Pushes a system wake into the agent's durable inbox; it is appended to the input of the agent's next turn.
/// `key` makes the push idempotent; `attachment` is linked from the transcript notice.
pub fn enqueue_system_wake(
    tx: &mut Tx,
    agent_id: &str,
    key: &str,
    text: String,
    attachment: Option<v1::Ref>,
) -> Result<(), Rejection> {
    match push_system_notice(tx, agent_id, key, text, attachment)? {
        true => wake_if_idle(tx, agent_id),
        false => Ok(()),
    }
}

/// [`enqueue_system_wake`] without starting a turn; false when the inbox already holds `key`.
pub(super) fn push_system_notice(
    tx: &mut Tx,
    agent_id: &str,
    key: &str,
    text: String,
    attachment: Option<v1::Ref>,
) -> Result<bool, Rejection> {
    completion::reopen(tx, agent_id, Cause::System)?;
    let agent = tx
        .get::<v1::Agent>(agent_id)
        .cloned()
        .ok_or_else(not_found)?;
    if inbox_holds(tx, agent_id, key) {
        return Ok(false);
    }
    let ordinal = super::citations::next_ordinal(tx, &agent.thread_id)?;
    let id = tx.next_id("transcript");
    tx.put(v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &id, 1)),
        thread_id: agent.thread_id.clone(),
        turn_id: String::new(),
        ordinal,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: "system".to_owned(),
            text: text.clone(),
            continuation_ref: attachment,
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32),
            author_label: Some("System".to_owned()),
        })),
        ..Default::default()
    });
    tx.internal()
        .agents
        .entry(agent_id.to_owned())
        .or_default()
        .system_inbox
        .push(SystemWake {
            key: key.to_owned(),
            text,
            transcript_id: id,
            claimed_by: None,
        });
    Ok(true)
}

/// Whether `key` is still waiting in the agent's inbox.
pub(crate) fn inbox_holds(tx: &Tx, agent_id: &str, key: &str) -> bool {
    tx.internal_ref()
        .agents
        .get(agent_id)
        .is_some_and(|meta| meta.system_inbox.iter().any(|wake| wake.key == key))
}

/// A notice `enqueue_system_wake` wrote: its `continuation_ref` is an attachment its text names, never its body.
pub(crate) fn is_system_notice(segment: &v1::TextSegment) -> bool {
    segment.author_role == Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32)
}

/// An inbox notice no turn has carried: only a Send payload delivers it, never transcript replay.
pub(crate) fn is_undelivered_wake(item: &v1::TranscriptItem) -> bool {
    item.turn_id.is_empty()
        && matches!(
            &item.body,
            Some(v1::transcript_item::Body::Text(segment)) if is_system_notice(segment)
        )
}

/// Drops a queued wake that no longer applies.
pub(crate) fn withdraw_system_wake(tx: &mut Tx, agent_id: &str, key: &str) {
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.system_inbox.retain(|wake| wake.key != key);
    }
}

/// Turn-boundary hook: continues the agent, then whoever waits for the account its turn may have freed.
pub fn on_turn_settled(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    wake_if_idle(tx, agent_id)?;
    delivery::hold_unroutable(tx, agent_id)?;
    let account = tx
        .get::<v1::Pin>(agent_id)
        .map(|pin| pin.account_key.clone());
    if let Some(account) = account {
        super::blockers::account_freed(tx, &account, None);
    }
    Ok(())
}

/// Placeholder text of a wake Send; its claim carries the inbox instead.
pub const WAKE_TEXT: &str = "[system wake]";

/// Intent-key prefix of wake Sends; owner Sends are keyed `send:` and can never produce it.
pub const WAKE_KEY_PREFIX: &str = "wake:";

pub(super) fn is_wake_send(intent_key: &str) -> bool {
    intent_key.starts_with(WAKE_KEY_PREFIX)
}

fn outbox_state(tx: &Tx, intent_key: &str) -> Result<Option<String>, Rejection> {
    tx.sql
        .query_row(
            "SELECT state FROM outbox WHERE intent_key = ?1",
            [intent_key],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_err)
}

/// Goes on after a delivery that ended without a turn. The inbox keeps its backoff: a failure never wakes at once.
pub(super) fn continue_after_failure(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    retry_waiting_work(tx, agent_id)?;
    delivery::hold_unroutable(tx, agent_id)
}

/// Retries the parked route and the queue; the inbox only behind a parked route, see [`continue_on_route`].
pub(super) fn retry_waiting_work(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    if crate::scheduler::credential::retry_held(tx, agent_id)?.stays() {
        return Ok(());
    }
    match super::blockers::retry_parked_route(tx, agent_id)? {
        true => continue_on_route(tx, agent_id),
        false => delivery::start_queued_work(tx, agent_id).map(drop),
    }
}

/// Goes on once the agent's route is settled: its queue starts now, but an inbox with a retry time keeps it, and an
/// open request keeps every inbox back. One without a retry time had only waited for the route.
pub(crate) fn continue_on_route(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    if start_next_work(tx, agent_id)? || start_gate::has_open_request(tx, agent_id) {
        return Ok(());
    }
    let meta = tx.internal_ref().agents.get(agent_id);
    match meta.is_some_and(|meta| meta.wake_retry_at_ms.is_none()) {
        true => wake_if_idle(tx, agent_id),
        false => Ok(()),
    }
}

/// Settles the parked route if it may land, then starts the next queued message; `true` when one started, or when a
/// credential hold keeps everything of the agent back, its inbox included.
fn start_next_work(tx: &mut Tx, agent_id: &str) -> Result<bool, Rejection> {
    if crate::scheduler::credential::retry_held(tx, agent_id)?.stays() {
        return Ok(true);
    }
    super::blockers::retry_parked_route(tx, agent_id)?;
    delivery::start_queued_work(tx, agent_id)
}

/// The one retry of everything an agent waits with: its parked route, then its queue, then its inbox. A queued or
/// running turn drains the inbox itself; otherwise an idle agent gets one ordinary Send for it.
#[doc(hidden)]
pub fn wake_if_idle(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    if start_next_work(tx, agent_id)? {
        return Ok(());
    }
    // A wake Send now would be the open work that keeps a decided route from landing; its landing wakes the agent.
    if crate::scheduler::parked_decision(tx, agent_id)?.is_some() {
        return Ok(());
    }
    // Answers wait in the inbox and arrive together; closing the last request wakes the agent.
    if start_gate::open_question(tx, agent_id).is_some() {
        return Ok(());
    }
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        return Ok(());
    };
    let Some(meta) = tx.internal_ref().agents.get(agent_id).cloned() else {
        return Ok(());
    };
    if meta.system_inbox.is_empty()
        || !meta.turn_settled
        || meta.explicit_stop
        || is_terminal(agent_state(&agent))
    {
        return Ok(());
    }
    // A wake staged earlier in this tx has no outbox row yet, so `unsettled_send` cannot see it.
    if let Some(key) = &meta.wake_send
        && outbox_state(tx, key)?.as_deref() != Some("done")
    {
        return Ok(());
    }
    if delivery::has_waiting_items(tx, agent_id) || super::unsettled_send_or_restart(tx, agent_id)?
    {
        // If that Send fails, maintenance still owes this inbox a wake.
        arm_wake_retry(tx, agent_id);
        return Ok(());
    }
    let mut hasher = sha2::Sha256::new();
    hasher.update(agent_id.as_bytes());
    for wake in &meta.system_inbox {
        hasher.update([0]);
        hasher.update(wake.transcript_id.as_bytes());
    }
    let hash = &hex::encode(hasher.finalize())[..16];
    let attempt = meta.wake_attempts + 1;
    let command_id = format!("{hash}-{attempt}");
    let intent_key = format!("{WAKE_KEY_PREFIX}{agent_id}:{command_id}");
    let turn_generation = meta.turn_generation + 1;
    let payload = AgentOutboxPayload::Send {
        agent_id: agent_id.to_owned(),
        thread_id: agent.thread_id,
        turn_id: format!("turn-{agent_id}-wake-{command_id}"),
        turn_generation,
        payload_text: WAKE_TEXT.to_owned(),
        attachments: Vec::new(),
        command_id,
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: turn_generation,
    };
    let now_ms = tx.now.timestamp_millis();
    let bytes = encode_intent(tx, agent_id, &payload)?;
    tx.enqueue(
        intent_key.clone(),
        OUTBOX_KIND_SEND,
        ("agents", agent_id),
        bytes,
    );
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.wake_send = Some(intent_key);
        meta.wake_attempts = attempt;
        // Stamped per attempt, never on the failure path: a released wake waits this long for the maintenance re-arm.
        meta.wake_retry_at_ms = Some(now_ms + retry_backoff_ms(attempt));
    }
    Ok(())
}

/// Gives the inbox a retry time unless it has one.
fn arm_wake_retry(tx: &mut Tx, agent_id: &str) {
    let now_ms = tx.now.timestamp_millis();
    if let Some(meta) = tx.internal().agents.get_mut(agent_id)
        && meta.wake_retry_at_ms.is_none()
    {
        meta.wake_retry_at_ms = Some(now_ms + retry_backoff_ms(meta.wake_attempts + 1));
    }
}

/// After a delivery that started no turn: a notice left in the inbox with nothing to carry it gets a retry time.
pub(super) fn owe_inbox_a_retry(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let meta = tx.internal_ref().agents.get(agent_id);
    let waits = meta.is_some_and(|meta| !meta.system_inbox.is_empty());
    if waits && !super::unsettled_send_or_restart(tx, agent_id)? {
        arm_wake_retry(tx, agent_id);
    }
    Ok(())
}

/// Claim-tx hook for every Send: copies the inbox entries no other in-flight Send holds into its text and
/// marks them held by it; false for a wake Send with nothing to deliver. Entries leave only when it starts.
pub(super) fn copy_into_send(
    tx: &mut Tx,
    intent_key: &str,
    agent_id: &str,
    payload_text: &mut String,
) -> Result<bool, Rejection> {
    let entries = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .map(|meta| meta.system_inbox.clone())
        .unwrap_or_default();
    let mut kept = Vec::with_capacity(entries.len());
    let mut texts = Vec::new();
    for mut wake in entries {
        if !super::watchers::wake_is_current(tx, &wake.key)? {
            continue;
        }
        let held_elsewhere = match &wake.claimed_by {
            Some(other) if other != intent_key => {
                outbox_state(tx, other)?.as_deref() == Some("claimed")
            }
            _ => false,
        };
        if !held_elsewhere {
            wake.claimed_by = Some(intent_key.to_owned());
            texts.push(wake.text.clone());
        }
        kept.push(wake);
    }
    if let Some(meta) = tx.internal().agents.get_mut(agent_id) {
        meta.system_inbox = kept;
    }
    let base = (!is_wake_send(intent_key)).then_some(payload_text.as_str());
    if base.is_none() && texts.is_empty() {
        return Ok(false);
    }
    let full = base
        .into_iter()
        .chain(texts.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\n\n");
    *payload_text = full;
    Ok(true)
}

/// Settle hook for a Send whose turn started: the entries it carried leave the inbox, stamped with its turn.
pub(super) fn on_send_started(
    tx: &mut Tx,
    agent_id: &str,
    intent_key: &str,
    turn_id: &str,
) -> Result<(), Rejection> {
    let Some(meta) = tx.internal().agents.get_mut(agent_id) else {
        return Ok(());
    };
    let (delivered, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut meta.system_inbox)
        .into_iter()
        .partition(|wake| wake.claimed_by.as_deref() == Some(intent_key));
    meta.system_inbox = kept;
    if !delivered.is_empty() {
        meta.wake_attempts = 0;
        meta.wake_retry_at_ms = None;
    }
    for wake in delivered {
        let notice = tx.transcripts().get(&wake.transcript_id);
        if let Some(mut item) = notice.map_err(crate::transcript::unreadable)? {
            item.turn_id = turn_id.to_owned();
            bump(&mut item.r#ref);
            tx.put(item);
        }
    }
    Ok(())
}

fn sql_err(_: rusqlite::Error) -> Rejection {
    issue(IssueCode::Unsupported)
}

const RETRY_BASE_MS: i64 = 30_000;
const RETRY_CAP_MS: i64 = 10 * 60 * 1000;

fn retry_backoff_ms(attempt: u32) -> i64 {
    (RETRY_BASE_MS << attempt.saturating_sub(1).min(16)).min(RETRY_CAP_MS)
}

#[cfg(test)]
mod activity_tests;
