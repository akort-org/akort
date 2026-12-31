use std::collections::BTreeSet;

use super::permissions::{fetch_session, left_open};
use super::*;

const MAX_PARENT_DEPTH: usize = 16;

/// Result of walking a session's `parentID` chain on one host.
pub(super) enum RootResolution {
    Owned(String, Arc<SessionSlot>),
    /// The chain ends in an existing session without a parent that has no slot here yet.
    NotRegistered,
    /// The parent chain cannot be proven (missing session, cycle, or too deep).
    Unprovable(String),
}

#[derive(Default)]
pub(super) struct BackgroundTasks {
    pub(super) retired: bool,
    pub(super) tasks: tokio::task::JoinSet<()>,
}

/// Incremental SSE decoder yielding each event's joined `data:` payload.
#[derive(Default)]
pub(super) struct SseDecoder {
    buffer: Vec<u8>,
    data: Vec<String>,
}

impl SseDecoder {
    pub(super) fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = self.buffer.drain(..=newline).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(self.data.join("\n"));
                    self.data.clear();
                }
                continue;
            }
            let line = String::from_utf8_lossy(&line);
            if let Some(rest) = line.strip_prefix("data") {
                let rest = rest.strip_prefix(':').unwrap_or(rest);
                self.data
                    .push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
            }
        }
        events
    }
}

pub(super) struct ActiveTurn {
    pub(super) attempt: TurnAttempt,
    pub(super) message_id: String,
    /// Set once `session.inbox.delivered` names `message_id`; events before that are not this turn's.
    pub(super) delivered: bool,
    /// Adopted on reattach but not yet proven by the host: it reports nothing and a lost stream discards it silently.
    pub(super) speculative: bool,
    /// The event stream generation an adopted turn is bound to; only that generation's events and loss concern it.
    pub(super) stream: Option<u64>,
}

pub(super) struct ToolCall {
    /// Unknown for a call of a resumed turn that started before this process listened.
    name: Option<String>,
    stage: CallStage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallStage {
    Started,
    /// Reported to the observer.
    Called,
    Ended,
}

#[derive(Default)]
pub(super) struct TurnState {
    pub(super) active: Option<ActiveTurn>,
    pub(super) accepted: VecDeque<(String, TurnAccepted)>,
    /// The active turn's tool calls by id, kept past their end so that a second result is noticed.
    pub(super) tools: BTreeMap<String, ToolCall>,
    /// `provider/model` of each step this process saw start, by assistant message id; a step first seen ending has no model and reports no usage.
    pub(super) step_models: BTreeMap<String, String>,
    pub(super) cumulative_input_tokens: u64,
}

pub(super) struct SessionSlot {
    pub(super) agent_id: String,
    /// The binding's own identity; every usage sample carries it, never the live session's.
    pub(super) identity: SampleSession,
    /// The supervisor slot of the session's host: the account, or the account and agent when contained.
    pub(super) host_slot: String,
    pub(super) binding: SessionBinding,
    pub(super) host: Arc<HostInstance<Arc<OpenCodeHost>>>,
    pub(super) started: Instant,
    pub(super) turn: Mutex<TurnState>,
    /// Serialises delivery and cancellation so a cancel never slips in before an acceptance.
    pub(super) delivering: tokio::sync::Mutex<()>,
    pub(super) permissions: Permissions,
}

/// What one host event means for the session it names.
pub(super) enum Effect {
    Text(TurnAttempt, String),
    Tool(TurnAttempt, ToolCallEvent),
    ToolResult(TurnAttempt, ToolResultEvent),
    Usage(TurnAttempt, UsageSample),
    /// A failed turn carries the provider evidence, reported before the settle.
    Settled(TurnAttempt, TurnOutcome, Option<ProviderSignal>),
}

impl SessionSlot {
    /// Folds one event in; returns what to report, attributing only to the delivered attempt.
    pub(super) fn apply_from(&self, stream: u64, kind: &str, data: &Value) -> Option<Effect> {
        let mut turn = self.turn.lock();
        if let Some(active) = turn.active.as_ref()
            && (active.speculative || active.stream.is_some_and(|bound| bound != stream))
        {
            return None;
        }
        if kind == "session.inbox.delivered" {
            if let Some(active) = turn.active.as_mut()
                && data["inboxID"] == active.message_id.as_str()
            {
                active.delivered = true;
            }
            return None;
        }
        let active = turn.active.as_mut().filter(|active| active.delivered)?;
        let attempt = active.attempt.clone();
        // Only an adopted turn is bound to a stream.
        let resumed = active.stream.is_some();
        match kind {
            "session.step.started" => {
                let step = data["assistantMessageID"].as_str()?;
                let model = &data["model"];
                let (provider, id) = (model["providerID"].as_str()?, model["id"].as_str()?);
                turn.step_models
                    .insert(step.to_owned(), format!("{provider}/{id}"));
                None
            }
            "session.text.delta" => {
                let delta = data["delta"].as_str().filter(|delta| !delta.is_empty())?;
                Some(Effect::Text(attempt, delta.to_owned()))
            }
            "session.tool.input.started" => {
                let (id, name) = (data["id"].as_str()?, data["name"].as_str()?);
                turn.tools.entry(id.to_owned()).or_insert(ToolCall {
                    name: Some(name.to_owned()),
                    stage: CallStage::Started,
                });
                None
            }
            "session.tool.called" => {
                let id = data["id"].as_str()?.to_owned();
                let Some(call) = turn.tools.get_mut(&id) else {
                    tracing::warn!(
                        code = "opencode_tool_call_without_name",
                        call_id = %id,
                        "opencode ran a tool whose start was not seen; the call is not reported"
                    );
                    return None;
                };
                if call.stage != CallStage::Started {
                    return None;
                }
                call.stage = CallStage::Called;
                let name = call.name.clone()?;
                Some(Effect::Tool(
                    attempt,
                    ToolCallEvent {
                        id,
                        name,
                        arguments_json: data["input"].to_string(),
                    },
                ))
            }
            "session.tool.success" | "session.tool.failed" => {
                let id = data["id"].as_str()?;
                match turn.tools.get(id).map(|call| call.stage) {
                    Some(CallStage::Called) => {}
                    Some(CallStage::Ended) => {
                        tracing::warn!(
                            code = "tool_result_repeated",
                            call_id = id,
                            "opencode ended a tool call twice; the later result is dropped"
                        );
                        return None;
                    }
                    None if resumed => tracing::warn!(
                        code = "tool_result_of_resumed_turn",
                        call_id = id,
                        "this daemon did not see the tool call; the ledger decides on its result"
                    ),
                    Some(CallStage::Started) | None => {
                        tracing::warn!(
                            code = "tool_result_without_call",
                            call_id = id,
                            "opencode ended a tool call this turn never reported; its result is dropped"
                        );
                        return None;
                    }
                }
                let ended = turn.tools.entry(id.to_owned()).or_insert(ToolCall {
                    name: None,
                    stage: CallStage::Ended,
                });
                ended.stage = CallStage::Ended;
                Some(Effect::ToolResult(
                    attempt,
                    ToolResultEvent {
                        id: id.to_owned(),
                        succeeded: kind == "session.tool.success",
                        output: tool_output(id, data),
                    },
                ))
            }
            "session.step.ended" => {
                let step = data["assistantMessageID"].as_str()?;
                let model_key = turn.step_models.remove(step)?;
                let tokens = &data["tokens"];
                let count = |value: &Value| value.as_f64().unwrap_or(0.0) as u64;
                let call = CallUsage {
                    call_key: format!("{}#{step}", attempt.intent_key),
                    model_key,
                    uncached_input_tokens: count(&tokens["input"]),
                    cached_read_tokens: count(&tokens["cache"]["read"]),
                    // opencode reports one cache-write count without a TTL; 5m is the provider default.
                    cache_write_5m_tokens: count(&tokens["cache"]["write"]),
                    output_tokens: count(&tokens["output"]),
                    reasoning_tokens: count(&tokens["reasoning"]),
                    // opencode reports 0 for an unpriced model, so only a positive cost is a price.
                    cost_micros: data["cost"]
                        .as_f64()
                        .filter(|cost| *cost > 0.0)
                        .map(|cost| (cost * 1_000_000.0).round() as u64),
                    ..CallUsage::default()
                };
                let input = call.uncached_input_tokens
                    + call.cached_read_tokens
                    + call.cache_write_5m_tokens;
                turn.cumulative_input_tokens += input;
                Some(Effect::Usage(
                    attempt,
                    UsageSample {
                        context_tokens: input + call.output_tokens,
                        cumulative_input_tokens: turn.cumulative_input_tokens,
                        elapsed: self.started.elapsed(),
                        session: Some(self.identity.clone()),
                        call: Some(call),
                    },
                ))
            }
            "session.execution.succeeded" => self.settle(&mut turn, TurnOutcome::Completed, None),
            "session.execution.interrupted" => self.settle(&mut turn, TurnOutcome::Cancelled, None),
            "session.execution.failed" => {
                let (outcome, signal) = failure(&data["error"]);
                self.settle(&mut turn, outcome, signal)
            }
            _ => None,
        }
    }

    fn settle(
        &self,
        turn: &mut TurnState,
        outcome: TurnOutcome,
        signal: Option<ProviderSignal>,
    ) -> Option<Effect> {
        turn.tools.clear();
        turn.step_models.clear();
        turn.active
            .take()
            .map(|active| Effect::Settled(active.attempt, outcome, signal))
    }

    /// What losing `stream` does to the active turn: a speculative one is dropped silently, one bound to another generation is untouched, any other fails.
    pub(super) fn stream_lost(&self, stream: u64) -> Option<Effect> {
        let mut turn = self.turn.lock();
        match turn.active.as_ref() {
            Some(active) if active.speculative => {
                turn.active = None;
                None
            }
            Some(active) if active.stream.is_some_and(|bound| bound != stream) => None,
            Some(_) => self.settle(
                &mut turn,
                TurnOutcome::Failed("opencode event stream ended".into()),
                None,
            ),
            None => None,
        }
    }

    /// Settles the active attempt regardless of delivery, for cancels and lost streams.
    pub(super) fn settle_now(&self, outcome: TurnOutcome) -> Option<Effect> {
        self.settle(&mut self.turn.lock(), outcome, None)
    }

    /// Settles `attempt` only while it is the active one, so a cancel of a finished turn never settles its successor.
    pub(super) fn settle_attempt(
        &self,
        attempt: &TurnAttempt,
        outcome: TurnOutcome,
        signal: Option<ProviderSignal>,
    ) -> Option<Effect> {
        let mut turn = self.turn.lock();
        match turn.active.as_ref() {
            Some(active) if active.attempt == *attempt => self.settle(&mut turn, outcome, signal),
            _ => None,
        }
    }

    /// The host proved that `attempt`'s prompt left the inbox.
    pub(super) fn mark_delivered(&self, attempt: &TurnAttempt) {
        if let Some(active) = self.turn.lock().active.as_mut()
            && active.attempt == *attempt
        {
            active.delivered = true;
        }
    }

    pub(super) fn tool_name(&self, call_id: &str) -> Option<String> {
        self.turn.lock().tools.get(call_id)?.name.clone()
    }

    pub(super) fn accepted(&self, intent_key: &str) -> Option<TurnAccepted> {
        self.turn
            .lock()
            .accepted
            .iter()
            .find(|(key, _)| key == intent_key)
            .map(|(_, accepted)| accepted.clone())
    }

    pub(super) fn remember(&self, intent_key: &str, accepted: &TurnAccepted) {
        let mut turn = self.turn.lock();
        turn.accepted
            .push_back((intent_key.to_owned(), accepted.clone()));
        if turn.accepted.len() > ACCEPTED_INTENTS_KEPT {
            turn.accepted.pop_front();
        }
    }
}

/// The text of a finished call's `content`, else its `error.message`.
fn tool_output(id: &str, data: &Value) -> String {
    let parts = data["content"].as_array().map_or(&[][..], Vec::as_slice);
    let texts: Vec<&str> = parts
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect();
    if texts.len() < parts.len() {
        tracing::warn!(
            code = "opencode_tool_result_not_text",
            call_id = id,
            left_out = parts.len() - texts.len(),
            "opencode tool result holds content that is not text; only its text is reported"
        );
    }
    let text = texts.join("\n");
    match text.is_empty() {
        true => data["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        false => text,
    }
}

/// The provider evidence in a failed execution's `error`, if opencode attributes the failure to the provider.
pub(super) fn failure_signal(error: &Value) -> Option<ProviderSignal> {
    let nested = &error["data"];
    let fields = |name: &str| [&error[name], &nested[name]];
    let status = ["statusCode", "status"]
        .into_iter()
        .flat_map(fields)
        .find_map(|value| {
            value
                .as_u64()
                .and_then(|status| u16::try_from(status).ok())
                .filter(|status| (100..600).contains(status))
        });
    let tag = ["type", "name", "_tag", "code"]
        .into_iter()
        .flat_map(fields)
        .find_map(Value::as_str)
        .unwrap_or_default();
    let message = [
        error.as_str(),
        error["message"].as_str(),
        nested["message"].as_str(),
        error["responseBody"].as_str(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    let header = |name: &str| {
        let headers = [&error["responseHeaders"], &nested["responseHeaders"]];
        headers
            .into_iter()
            .filter_map(Value::as_object)
            .flatten()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .and_then(|(_, value)| {
                value
                    .as_f64()
                    .or_else(|| value.as_str()?.trim().parse().ok())
            })
            .filter(|value| value.is_finite() && *value >= 0.0)
    };
    let retry_after_ms = header("retry-after-ms")
        .or_else(|| header("retry-after").map(|seconds| seconds * 1000.0))
        .map(|ms| ms.round() as u64)
        .or_else(|| wait_ms(&message));
    provider_signal(
        &Failure {
            source: "opencode",
            status,
            tag,
            message: &message,
            retry_after_ms,
        },
        chrono::Utc::now(),
    )
}

#[derive(Default)]
pub(super) struct Shared {
    pub(super) sessions: Mutex<BTreeMap<String, Arc<SessionSlot>>>,
    /// Child-to-parent session links on each host, keyed by `(control_channel_uri, child_session_id)`.
    pub(super) child_parents: Mutex<BTreeMap<(String, String), String>>,
    /// Lookup and unowned-rejection tasks bound to this adapter's lifetime.
    pub(super) permission_tasks: Mutex<BackgroundTasks>,
    pub(super) observer: Option<Arc<dyn TurnObserver>>,
    pub(super) permissions: Option<Arc<dyn PermissionBroker>>,
    pub(super) missing_broker_logged: std::sync::atomic::AtomicBool,
    /// The event stream currently attached to each host, by control channel URI; a stream drops out the moment it ends.
    pub(super) live_streams: Mutex<BTreeMap<String, u64>>,
    pub(super) next_stream: std::sync::atomic::AtomicU64,
}

impl Shared {
    pub(super) async fn report(&self, agent_id: &str, effect: Effect) {
        let Some(observer) = &self.observer else {
            return;
        };
        match effect {
            Effect::Text(attempt, delta) => observer.on_text(agent_id, &attempt, &delta).await,
            Effect::Tool(attempt, call) => observer.on_tool_call(agent_id, &attempt, call).await,
            Effect::ToolResult(attempt, result) => {
                observer.on_tool_result(agent_id, &attempt, result).await;
            }
            Effect::Usage(attempt, sample) => {
                observer.on_attempt_usage(agent_id, &attempt, sample).await;
            }
            Effect::Settled(attempt, outcome, signal) => {
                if let Some(signal) = signal {
                    observer.on_provider_error(agent_id, &attempt, signal).await;
                }
                observer.on_turn_settled(agent_id, &attempt, outcome).await;
            }
        }
    }

    pub(super) fn stream_uri(&self, stream: u64) -> Option<String> {
        self.live_streams
            .lock()
            .iter()
            .find(|(_, id)| **id == stream)
            .map(|(uri, _)| uri.clone())
    }

    pub(super) fn host_for_uri(&self, uri: &str) -> Option<Arc<OpenCodeHost>> {
        self.sessions
            .lock()
            .values()
            .find(|slot| slot.host.control_channel_uri == uri)
            .map(|slot| slot.host.handle.clone())
    }

    pub(super) fn remember_child(&self, uri: &str, child_id: &str, parent_id: &str) {
        if !child_id.is_empty() && !parent_id.is_empty() && child_id != parent_id {
            self.child_parents
                .lock()
                .insert((uri.to_owned(), child_id.to_owned()), parent_id.to_owned());
        }
    }

    pub(super) fn known_children_of(&self, uri: &str, root_session_id: &str) -> Vec<String> {
        let parents = self.child_parents.lock();
        let mut out = Vec::new();
        for (entry_uri, child_id) in parents.keys() {
            if entry_uri != uri {
                continue;
            }
            let mut current = child_id.as_str();
            let mut seen = BTreeSet::new();
            for _ in 0..MAX_PARENT_DEPTH {
                if !seen.insert(current) {
                    break;
                }
                let Some(parent) = parents.get(&(uri.to_owned(), current.to_owned())) else {
                    break;
                };
                if parent == root_session_id {
                    out.push(child_id.clone());
                    break;
                }
                current = parent.as_str();
            }
        }
        out
    }

    /// Spawns a permission task bound to this adapter's lifetime; ignored once retired.
    pub(super) fn spawn_permission_task(&self, work: impl Future<Output = ()> + Send + 'static) {
        let mut bg = self.permission_tasks.lock();
        if !bg.retired {
            while bg.tasks.try_join_next().is_some() {}
            bg.tasks.spawn(work);
        }
    }

    /// Resolves `session_id` to an owned root slot using cached parent links only, without HTTP.
    pub(super) fn cached_root_slot(
        &self,
        uri: &str,
        session_id: &str,
    ) -> Option<(String, Arc<SessionSlot>)> {
        let mut current = session_id.to_owned();
        let mut seen = BTreeSet::new();
        for _ in 0..MAX_PARENT_DEPTH {
            if !seen.insert(current.clone()) {
                return None;
            }
            if let Some(slot) = self
                .sessions
                .lock()
                .get(&current)
                .filter(|slot| slot.host.control_channel_uri == uri)
                .cloned()
            {
                return Some((current, slot));
            }
            let parent = self
                .child_parents
                .lock()
                .get(&(uri.to_owned(), current.clone()))
                .cloned()?;
            current = parent;
        }
        None
    }

    /// Walks `parentID` links (cached or via `GET /api/session/{id}`) to classify `session_id` on `uri`.
    pub(super) async fn resolve_root_slot(
        &self,
        uri: &str,
        host: &OpenCodeHost,
        session_id: &str,
    ) -> Result<RootResolution, String> {
        let mut current = session_id.to_owned();
        let mut seen = BTreeSet::new();
        for _ in 0..MAX_PARENT_DEPTH {
            if !seen.insert(current.clone()) {
                return Ok(RootResolution::Unprovable(format!(
                    "parent cycle at session {current}"
                )));
            }
            if let Some(slot) = self
                .sessions
                .lock()
                .get(&current)
                .filter(|slot| slot.host.control_channel_uri == uri)
                .cloned()
            {
                return Ok(RootResolution::Owned(current, slot));
            }
            let cached = self
                .child_parents
                .lock()
                .get(&(uri.to_owned(), current.clone()))
                .cloned();
            let parent = match cached {
                Some(parent) => Some(parent),
                None => {
                    let Some(session) = fetch_session(host, &current).await? else {
                        return Ok(RootResolution::Unprovable(format!(
                            "session {current} not found"
                        )));
                    };
                    match session["parentID"]
                        .as_str()
                        .filter(|parent| !parent.is_empty())
                    {
                        Some(parent) => {
                            self.remember_child(uri, &current, parent);
                            Some(parent.to_owned())
                        }
                        None => None,
                    }
                }
            };
            match parent {
                Some(parent) => current = parent,
                None => return Ok(RootResolution::NotRegistered),
            }
        }
        Ok(RootResolution::Unprovable(format!(
            "parent chain exceeded {MAX_PARENT_DEPTH} hops"
        )))
    }

    pub(super) async fn dispatch(self: &Arc<Self>, stream: u64, payload: &str) {
        let Ok(event) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        let (Some(kind), Some(session_id)) =
            (event["type"].as_str(), event["data"]["sessionID"].as_str())
        else {
            return;
        };
        if kind == "session.created" {
            if let (Some(uri), Some(parent_id)) =
                (self.stream_uri(stream), event["data"]["parentID"].as_str())
            {
                self.remember_child(&uri, session_id, parent_id);
            }
            return;
        }
        if kind == "session.deleted" {
            if let Some(uri) = self.stream_uri(stream) {
                self.child_parents
                    .lock()
                    .remove(&(uri, session_id.to_owned()));
            }
            return;
        }
        let Some(slot) = self.sessions.lock().get(session_id).cloned() else {
            if matches!(kind, "permission.asked" | "permission.replied") {
                let Some(uri) = self.stream_uri(stream) else {
                    return;
                };
                if let Some((root_id, slot)) = self.cached_root_slot(&uri, session_id) {
                    let _ = self
                        .on_permission(&root_id, session_id, &slot, stream, kind, &event["data"])
                        .await;
                    return;
                }
                let Some(host) = self.host_for_uri(&uri) else {
                    return;
                };
                let shared = self.clone();
                let ask_session_id = session_id.to_owned();
                let is_ask = kind == "permission.asked";
                let data = event["data"].clone();
                self.spawn_permission_task(async move {
                    match shared.resolve_root_slot(&uri, &host, &ask_session_id).await {
                        Ok(RootResolution::Owned(root_id, slot)) => {
                            shared.reconcile(&root_id, &slot);
                        }
                        Ok(RootResolution::NotRegistered) => {
                            if is_ask {
                                left_open(&ask_session_id, &data);
                            }
                        }
                        Ok(RootResolution::Unprovable(reason)) | Err(reason) => {
                            if is_ask {
                                shared
                                    .reject_unowned_ask(&ask_session_id, &host, &data, &reason)
                                    .await;
                            }
                        }
                    }
                });
            }
            return;
        };
        // Before the fold, which drops every event outside a delivered attempt.
        if self
            .on_permission(session_id, session_id, &slot, stream, kind, &event["data"])
            .await
        {
            return;
        }
        if let Some(effect) = slot.apply_from(stream, kind, &event["data"]) {
            self.report(&slot.agent_id, effect).await;
        }
    }

    /// Fails every in-flight turn on `uri` that this stream carried: events lost with it can no longer be attributed.
    pub(super) async fn stream_lost(&self, uri: &str, stream: u64) {
        for (agent_id, effect) in self.lose_stream(uri, stream, || {}) {
            self.report(&agent_id, effect).await;
        }
    }

    /// Drops `stream` as the host's live generation and decides every slot on it, all under the lock [`Self::promote`] checks that generation with, so an adoption sees either the loss or an adopted turn the loss then fails. `between` runs after the drop and before the decisions.
    pub(super) fn lose_stream(
        &self,
        uri: &str,
        stream: u64,
        between: impl FnOnce(),
    ) -> Vec<(String, Effect)> {
        let mut live = self.live_streams.lock();
        if live.get(uri) == Some(&stream) {
            live.remove(uri);
            self.child_parents
                .lock()
                .retain(|(entry_uri, _), _| entry_uri != uri);
        }
        between();
        let slots: Vec<_> = self
            .sessions
            .lock()
            .values()
            .filter(|slot| slot.host.control_channel_uri == uri)
            .cloned()
            .collect();
        slots
            .iter()
            .filter_map(|slot| Some((slot.agent_id.clone(), slot.stream_lost(stream)?)))
            .collect()
    }

    /// Makes a speculative adopted turn real, only while `stream` is still the host's live generation; the check and the promotion share one lock with [`Self::lose_stream`]. `gap` runs between them.
    pub(super) fn promote(
        &self,
        slot: &SessionSlot,
        attempt: &TurnAttempt,
        stream: u64,
        delivered: bool,
        gap: impl FnOnce(),
    ) -> bool {
        let live = self.live_streams.lock();
        let current = live.get(&slot.host.control_channel_uri) == Some(&stream);
        gap();
        let mut turn = slot.turn.lock();
        match turn.active.as_mut() {
            Some(active) if current && active.speculative && active.attempt == *attempt => {
                active.speculative = false;
                active.delivered = delivered;
                slot.permissions.decide();
                true
            }
            _ => false,
        }
    }
}
