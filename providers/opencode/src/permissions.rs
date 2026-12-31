//! OpenCode's permission asks: read from its events and its list of open requests, decided by the broker, answered over HTTP.

use akort_providers::permission::{AskKey, PermissionAsk, Recorded, ToolEffect, Verdict};

use super::session::RootResolution;
use super::*;

mod book;

pub(super) use book::Permissions;
use book::{Begun, Stage};

const NO_TURN: &str = "no turn is running, so nothing can be approved";
const NO_BROKER: &str = "this session has no way to ask the owner";
const NO_TOOL_NAME: &str = "the request does not name a tool";
const UNOWNED_SESSION: &str = "this session's parent cannot be proven, so nothing can be approved";
/// Tries for one reply or one list; each is bounded by the host's own request timeout.
const TRIES: u32 = 3;
const FIRST_BACKOFF: Duration = Duration::from_millis(250);

/// Who an ask read now belongs to.
enum Owner {
    Turn(TurnAttempt),
    /// The prompt was sent, but its delivery was not seen: only the host can tell.
    Unsure(TurnAttempt, String),
    /// A turn may still be adopted, and the reconcile after that decides.
    Later,
    Nobody,
}

fn denied(reason: &str) -> Recorded {
    Recorded::Decided(Verdict::Deny {
        reason: reason.to_owned(),
    })
}

fn owner_of(slot: &SessionSlot, stream: Option<u64>) -> Owner {
    let undecided = slot.permissions.undecided();
    let turn = slot.turn.lock();
    match &turn.active {
        None if undecided => Owner::Later,
        None => Owner::Nobody,
        Some(active) if active.speculative => Owner::Later,
        Some(active) if stream.is_some() && active.stream.is_some() && active.stream != stream => {
            Owner::Later
        }
        Some(active) if active.delivered => Owner::Turn(active.attempt.clone()),
        Some(active) => Owner::Unsure(active.attempt.clone(), active.message_id.clone()),
    }
}

/// A transient failure is worth another try; anything else is the host's final word.
fn retryable(status: StatusCode) -> bool {
    status.is_server_error()
        || matches!(
            status,
            StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
        )
}

/// Every request the host holds open for the session; a session it does not know has none.
async fn list_open(host: &OpenCodeHost, session_id: &str) -> Result<Vec<Value>, String> {
    let path = format!("/api/session/{session_id}/permission");
    let mut backoff = FIRST_BACKOFF;
    let mut failure = String::new();
    for attempt in 0..TRIES {
        if attempt > 0 {
            tokio::time::sleep(backoff).await;
            backoff *= 2;
        }
        match host.call(Method::GET, &path, None).await {
            Ok(reply) if reply.status == StatusCode::NOT_FOUND => return Ok(Vec::new()),
            Ok(reply) if reply.status.is_success() => {
                return match reply.json()["data"].take() {
                    Value::Array(asks) => Ok(asks),
                    _ => Err("the list of permission requests is not a list".into()),
                };
            }
            Ok(reply) => {
                failure = format!("HTTP {}", reply.status);
                if !retryable(reply.status) {
                    break;
                }
            }
            Err(error) => failure = error.to_string(),
        }
    }
    Err(failure)
}

/// Fetches one session with the usual retries; `Ok(None)` means 404 (the session does not exist).
pub(super) async fn fetch_session(
    host: &OpenCodeHost,
    session_id: &str,
) -> Result<Option<Value>, String> {
    let path = format!("/api/session/{session_id}");
    let mut backoff = FIRST_BACKOFF;
    let mut failure = String::new();
    for attempt in 0..TRIES {
        if attempt > 0 {
            tokio::time::sleep(backoff).await;
            backoff *= 2;
        }
        match host.call(Method::GET, &path, None).await {
            Ok(reply) if reply.status == StatusCode::NOT_FOUND => return Ok(None),
            Ok(reply) if reply.status.is_success() => {
                return match reply.json()["data"].take() {
                    Value::Object(map) => Ok(Some(Value::Object(map))),
                    _ => Err("session response has no data object".into()),
                };
            }
            Ok(reply) => {
                failure = format!("HTTP {}", reply.status);
                if !retryable(reply.status) {
                    break;
                }
            }
            Err(error) => failure = error.to_string(),
        }
    }
    Err(failure)
}

/// Host-wide open permission requests across sessions; `Ok(None)` only when the endpoint returns 404.
async fn list_host_open(host: &OpenCodeHost) -> Result<Option<Vec<Value>>, String> {
    let mut backoff = FIRST_BACKOFF;
    let mut failure = String::new();
    for attempt in 0..TRIES {
        if attempt > 0 {
            tokio::time::sleep(backoff).await;
            backoff *= 2;
        }
        match host
            .call(Method::GET, "/api/permission/request", None)
            .await
        {
            Ok(reply) if reply.status == StatusCode::NOT_FOUND => return Ok(None),
            Ok(reply) if reply.status.is_success() => {
                return match reply.json()["data"].take() {
                    Value::Array(asks) => Ok(Some(asks)),
                    _ => Err("the host list of permission requests is not a list".into()),
                };
            }
            Ok(reply) => {
                failure = format!("HTTP {}", reply.status);
                if !retryable(reply.status) {
                    break;
                }
            }
            Err(error) => failure = error.to_string(),
        }
    }
    Err(failure)
}

impl Shared {
    /// Handles a permission event; `false` if `kind` is something else. Waits for the broker's `record` only.
    pub(super) async fn on_permission(
        self: &Arc<Self>,
        root_session_id: &str,
        ask_session_id: &str,
        slot: &Arc<SessionSlot>,
        stream: u64,
        kind: &str,
        data: &Value,
    ) -> bool {
        match kind {
            "permission.asked" => match owner_of(slot, Some(stream)) {
                Owner::Turn(attempt) => {
                    self.take_ask(root_session_id, ask_session_id, slot, data, Some(attempt))
                        .await
                }
                Owner::Nobody => {
                    self.take_ask(root_session_id, ask_session_id, slot, data, None)
                        .await
                }
                Owner::Unsure(..) => self.reconcile(root_session_id, slot),
                Owner::Later => left_open(ask_session_id, data),
            },
            "permission.replied" => self.on_replied(ask_session_id, slot, data),
            _ => return false,
        }
        true
    }

    /// Rejects an ask from a session whose parent cannot be proven, so no subagent waits forever.
    pub(super) async fn reject_unowned_ask(
        &self,
        session_id: &str,
        host: &OpenCodeHost,
        ask: &Value,
        reason: &str,
    ) {
        let Some(id) = ask["id"].as_str().filter(|id| !id.is_empty()) else {
            tracing::warn!(
                code = "permission_without_id",
                session = session_id,
                "an opencode permission request without an id cannot be answered"
            );
            return;
        };
        tracing::warn!(
            code = "permission_unowned_session",
            session = session_id,
            ask = id,
            reason,
            "opencode permission request came from a session whose parent cannot be proven; rejected"
        );
        let path = format!("/api/session/{session_id}/permission/{id}/reply");
        let body = json!({ "decision": "reject", "message": UNOWNED_SESSION });
        let mut backoff = FIRST_BACKOFF;
        let mut failure = String::new();
        for attempt in 0..TRIES {
            if attempt > 0 {
                tokio::time::sleep(backoff).await;
                backoff *= 2;
            }
            match host.call(Method::POST, &path, Some(&body)).await {
                Ok(reply) if reply.status.is_success() || reply.status == StatusCode::NOT_FOUND => {
                    return;
                }
                Ok(reply) => {
                    failure = format!("HTTP {}", reply.status);
                    if !retryable(reply.status) {
                        break;
                    }
                }
                Err(error) => failure = error.to_string(),
            }
        }
        tracing::warn!(
            code = "permission_unowned_reply_failed",
            session = session_id,
            ask = id,
            reason = %failure,
            "opencode did not take the rejection for an unowned session's permission request"
        );
    }

    /// Compares the cards with the requests the host holds open, in a task of the session.
    pub(super) fn reconcile(self: &Arc<Self>, session_id: &str, slot: &Arc<SessionSlot>) {
        let (shared, own, id) = (self.clone(), slot.clone(), session_id.to_owned());
        slot.permissions.spawn(async move {
            shared.reconcile_now(&id, &own).await;
        });
    }

    /// Reconciles every session on `uri`, whose event stream was just opened.
    pub(super) fn reconcile_host(self: &Arc<Self>, uri: &str) {
        let slots: Vec<_> = self
            .sessions
            .lock()
            .iter()
            .filter(|(_, slot)| slot.host.control_channel_uri == uri)
            .map(|(id, slot)| (id.clone(), slot.clone()))
            .collect();
        for (session_id, slot) in slots {
            self.reconcile(&session_id, &slot);
        }
    }

    /// Lets no session or background permission task of this adapter answer any more.
    pub(super) fn retire_permissions(&self) {
        {
            let mut bg = self.permission_tasks.lock();
            bg.retired = true;
            bg.tasks.abort_all();
        }
        for slot in self.sessions.lock().values() {
            slot.permissions.retire();
        }
    }

    /// Lists open asks for `root_session_id` and any child sessions proven to descend from it.
    async fn list_session_and_children(
        &self,
        root_session_id: &str,
        slot: &SessionSlot,
    ) -> Result<Vec<(String, Value)>, String> {
        let root_asks = list_open(&slot.host.handle, root_session_id).await?;
        let mut listed: Vec<(String, Value)> = root_asks
            .into_iter()
            .map(|ask| (root_session_id.to_owned(), ask))
            .collect();
        match list_host_open(&slot.host.handle).await? {
            Some(host_asks) => {
                for ask in host_asks {
                    let Some(ask_sid) = ask["sessionID"]
                        .as_str()
                        .filter(|sid| !sid.is_empty() && *sid != root_session_id)
                    else {
                        continue;
                    };
                    let id = ask["id"].as_str();
                    if id.is_some() && listed.iter().any(|(_, seen)| seen["id"].as_str() == id) {
                        continue;
                    }
                    match self
                        .resolve_root_slot(
                            &slot.host.control_channel_uri,
                            &slot.host.handle,
                            ask_sid,
                        )
                        .await?
                    {
                        RootResolution::Owned(owner_root, _) if owner_root == root_session_id => {
                            listed.push((ask_sid.to_owned(), ask));
                        }
                        RootResolution::Owned(..) | RootResolution::NotRegistered => {}
                        RootResolution::Unprovable(reason) => {
                            tracing::warn!(
                                code = "permission_unowned_session",
                                session = ask_sid,
                                ask = id,
                                reason = %reason,
                                "skipping host-listed permission request whose parent cannot be proven"
                            );
                        }
                    }
                }
            }
            None => {
                let children =
                    self.known_children_of(&slot.host.control_channel_uri, root_session_id);
                if !children.is_empty() {
                    tracing::warn!(
                        code = "permission_host_list_unavailable",
                        session = root_session_id,
                        "opencode host-wide permission list returned 404; listing known child sessions only"
                    );
                }
                for child_id in children {
                    let child_asks = list_open(&slot.host.handle, &child_id).await?;
                    for ask in child_asks {
                        listed.push((child_id.clone(), ask));
                    }
                }
            }
        }
        Ok(listed)
    }

    async fn reconcile_now(self: &Arc<Self>, session_id: &str, slot: &Arc<SessionSlot>) {
        let _one = slot.permissions.reconciling.lock().await;
        let _listing = slot.permissions.start_listing();
        // Read before the list: a card that exists now and is not listed afterwards is really gone.
        let cards = match &self.permissions {
            Some(broker) => {
                broker
                    .outstanding(&slot.agent_id, slot.binding.session_gen)
                    .await
            }
            None => Vec::new(),
        };
        let listed = match self.list_session_and_children(session_id, slot).await {
            Ok(listed) => listed,
            Err(reason) => return self.unlisted(session_id, slot, &reason).await,
        };
        if let Some(broker) = &self.permissions {
            for card in cards {
                let id = match serde_json::from_str::<String>(&card.key.provider_request_ref) {
                    Ok(id) => id,
                    Err(error) => {
                        tracing::warn!(code = "permission_card_unreadable", session = session_id, %error, "a card names no opencode request; closed");
                        broker.cancel(&card.key).await;
                        continue;
                    }
                };
                if listed.iter().any(|(_, ask)| ask["id"] == id.as_str())
                    || slot.permissions.has_ended(&id)
                {
                    continue;
                }
                let delivered = match (slot.permissions.stage(&id), &card.decision) {
                    // The task that sends the reply learns what became of it.
                    (Some(Stage::Replying(_)), _) | (None, Some(Verdict::Withdrawn)) => continue,
                    (Some(Stage::Recording), _) => {
                        // Its recorder finds it over and closes the card.
                        slot.permissions.finish(&id);
                        continue;
                    }
                    (Some(Stage::Waiting), _) => {
                        slot.permissions.finish(&id);
                        false
                    }
                    (None, decision) => decision.is_some(),
                };
                match delivered {
                    true => broker.delivered(&card.key).await,
                    false => broker.cancel(&card.key).await,
                }
            }
        }
        for (ask_session_id, ask) in &listed {
            match owner_of(slot, None) {
                Owner::Turn(attempt) => {
                    self.take_ask(session_id, ask_session_id, slot, ask, Some(attempt))
                        .await
                }
                Owner::Nobody => {
                    self.take_ask(session_id, ask_session_id, slot, ask, None)
                        .await
                }
                Owner::Later => left_open(ask_session_id, ask),
                Owner::Unsure(attempt, message_id) => {
                    match slot.host.handle.prompt_state(session_id, &message_id).await {
                        // The ask was open while the prompt still waited, so it is an older execution's.
                        Ok(PromptState::Absent | PromptState::Queued) => {
                            self.take_ask(session_id, ask_session_id, slot, ask, None)
                                .await;
                        }
                        Ok(PromptState::Open { .. }) => {
                            slot.mark_delivered(&attempt);
                            self.take_ask(session_id, ask_session_id, slot, ask, Some(attempt))
                                .await;
                        }
                        Ok(PromptState::Closed(_)) => left_open(ask_session_id, ask),
                        Err(error) => {
                            return self.unlisted(session_id, slot, &error.to_string()).await;
                        }
                    }
                }
            }
        }
    }

    /// Nobody can tell which asks are open: a running turn may wait for one for ever, so it ends.
    async fn unlisted(&self, session_id: &str, slot: &SessionSlot, reason: &str) {
        tracing::error!(
            code = "permission_list_failed",
            session = session_id,
            reason,
            "opencode did not list its open permission requests"
        );
        match owner_of(slot, None) {
            Owner::Turn(attempt) | Owner::Unsure(attempt, _) => {
                let what = format!("opencode did not list its permission requests: {reason}");
                self.end_blocked(session_id, slot, Some(&attempt), what)
                    .await;
            }
            Owner::Later | Owner::Nobody => slot.permissions.note_unlisted(),
        }
    }

    /// Records one ask and starts the task that answers it; without a turn it is rejected.
    async fn take_ask(
        self: &Arc<Self>,
        root_session_id: &str,
        ask_session_id: &str,
        slot: &Arc<SessionSlot>,
        ask: &Value,
        attempt: Option<TurnAttempt>,
    ) {
        let Some(id) = ask["id"].as_str().filter(|id| !id.is_empty()) else {
            tracing::warn!(
                code = "permission_without_id",
                session = ask_session_id,
                "an opencode permission request without an id cannot be answered"
            );
            return;
        };
        let key = attempt.map(|attempt| AskKey {
            agent_id: slot.agent_id.clone(),
            session_gen: slot.binding.session_gen,
            attempt,
            provider_request_ref: json!(id).to_string(),
        });
        if !slot.permissions.claim(id, key.clone()) {
            return;
        }
        let tool = ask["action"].as_str().filter(|tool| !tool.is_empty());
        let recorded = match (&key, tool, &self.permissions) {
            (None, tool, _) => {
                tracing::warn!(
                    code = "permission_without_turn",
                    session = ask_session_id,
                    tool,
                    "opencode asked for permission while no turn of ours runs; rejected"
                );
                denied(NO_TURN)
            }
            (_, None, _) => {
                tracing::warn!(
                    code = "permission_without_tool",
                    session = ask_session_id,
                    "opencode asked for permission without naming a tool; rejected"
                );
                denied(NO_TOOL_NAME)
            }
            (_, _, None) => {
                if !self
                    .missing_broker_logged
                    .swap(true, std::sync::atomic::Ordering::Relaxed)
                {
                    tracing::error!(
                        code = "permission_broker_missing",
                        "opencode adapter has no permission broker; every ask is rejected"
                    );
                }
                denied(NO_BROKER)
            }
            (Some(key), Some(tool), Some(broker)) => {
                broker
                    .record(PermissionAsk {
                        key: key.clone(),
                        stream_seq: None,
                        tool: tool.to_owned(),
                        effect: slot.ask_effect(ask),
                        paths: paths_of(ask),
                        input_json: input_of(ask),
                    })
                    .await
            }
        };
        let answer = {
            let (shared, slot) = (self.clone(), slot.clone());
            let (root_session_id, ask_session_id, id, key) = (
                root_session_id.to_owned(),
                ask_session_id.to_owned(),
                id.to_owned(),
                key.clone(),
            );
            async move {
                shared
                    .answer(
                        &root_session_id,
                        &ask_session_id,
                        &slot,
                        &id,
                        key.as_ref(),
                        recorded,
                    )
                    .await;
            }
        };
        match slot.permissions.begin(id, answer) {
            Begun::Started | Begun::Retired => {}
            Begun::Ended => self.close(key, false),
        }
    }

    /// Waits for the decision and sends it, until the server accepts it or the ask is over.
    async fn answer(
        &self,
        root_session_id: &str,
        ask_session_id: &str,
        slot: &Arc<SessionSlot>,
        id: &str,
        key: Option<&AskKey>,
        recorded: Recorded,
    ) {
        let verdict = match recorded {
            Recorded::Decided(verdict) => verdict,
            Recorded::Waiting(ticket) => ticket.verdict().await,
        };
        let (decision, body) = match verdict {
            Verdict::Allow => ("once", json!({ "decision": "once" })),
            // With a message the model reads the reason and goes on; without one opencode ends the run.
            Verdict::Deny { reason } => {
                ("reject", json!({ "decision": "reject", "message": reason }))
            }
            Verdict::Withdrawn => {
                slot.permissions.finish(id);
                return;
            }
        };
        if !slot.permissions.replying(id, decision) {
            return;
        }
        let path = format!("/api/session/{ask_session_id}/permission/{id}/reply");
        let mut backoff = FIRST_BACKOFF;
        // A try whose result is unknown may have been the one the server accepted.
        let mut maybe_accepted = false;
        let mut failure = String::new();
        for attempt in 0..TRIES {
            if attempt > 0 {
                tokio::time::sleep(backoff).await;
                backoff *= 2;
            }
            if !slot.permissions.is_open(id) {
                return;
            }
            if !self.is_current(root_session_id, slot, key) {
                tracing::info!(
                    session = ask_session_id,
                    ask = id,
                    "permission reply not sent: the session or its turn is over"
                );
                slot.permissions.finish(id);
                return;
            }
            match slot
                .host
                .handle
                .call(Method::POST, &path, Some(&body))
                .await
            {
                Ok(reply) if reply.status.is_success() => {
                    if let Some(ask) = slot.permissions.finish(id) {
                        self.close(ask.key, true);
                    }
                    return;
                }
                Ok(reply) if reply.status == StatusCode::NOT_FOUND => {
                    if let Some(ask) = slot.permissions.finish(id) {
                        if !maybe_accepted {
                            tracing::warn!(
                                code = "permission_reply_unwanted",
                                session = ask_session_id,
                                ask = id,
                                "opencode no longer holds this permission request; its card is closed"
                            );
                        }
                        self.close(ask.key, maybe_accepted);
                    }
                    return;
                }
                Ok(reply) => {
                    failure = format!("HTTP {}", reply.status);
                    if !retryable(reply.status) {
                        break;
                    }
                    maybe_accepted = true;
                }
                Err(error) => {
                    failure = error.to_string();
                    maybe_accepted = true;
                }
            }
        }
        if slot.permissions.finish(id).is_none() {
            return;
        }
        tracing::error!(
            code = "permission_reply_failed",
            session = ask_session_id,
            ask = id,
            reason = %failure,
            "opencode did not take the answer to its ask; ending the turn"
        );
        let what = format!("opencode did not get the answer to a permission request: {failure}");
        self.end_blocked(root_session_id, slot, key.map(|key| &key.attempt), what)
            .await;
    }

    /// Whether `slot` is still the session's object and the ask's turn is still the running one.
    fn is_current(&self, session_id: &str, slot: &Arc<SessionSlot>, key: Option<&AskKey>) -> bool {
        let same = self
            .sessions
            .lock()
            .get(session_id)
            .is_some_and(|current| Arc::ptr_eq(current, slot));
        same && key.is_none_or(|key| {
            let turn = slot.turn.lock();
            turn.active
                .as_ref()
                .is_some_and(|active| active.delivered && active.attempt == key.attempt)
        })
    }

    /// Fails the turn an ask blocks and interrupts the host, so that neither waits for ever.
    async fn end_blocked(
        &self,
        session_id: &str,
        slot: &SessionSlot,
        attempt: Option<&TurnAttempt>,
        reason: String,
    ) {
        // Held until the interrupt is sent, so that it cannot hit the next turn.
        let _delivering = slot.delivering.lock().await;
        let effect = match attempt {
            Some(attempt) => {
                let failed = slot.settle_attempt(attempt, TurnOutcome::Failed(reason), None);
                if failed.is_none() {
                    return;
                }
                failed
            }
            None => None,
        };
        let path = format!("/api/session/{session_id}/interrupt");
        let interrupted = slot.host.handle.call(Method::POST, &path, None).await;
        if let Err(error) = interrupted.and_then(|reply| reply.turn_ok("interrupt")) {
            tracing::warn!(code = "permission_interrupt_failed", session = session_id, %error, "could not interrupt an opencode session that waits for an answer");
        }
        if let Some(effect) = effect {
            self.report(&slot.agent_id, effect).await;
        }
    }

    /// The server closed a request: by our reply, with another one of the same message, or by itself.
    fn on_replied(&self, session_id: &str, slot: &SessionSlot, data: &Value) {
        let Some(id) = data["requestID"].as_str() else {
            tracing::warn!(
                code = "permission_reply_without_id",
                session = session_id,
                "an opencode permission reply names no request"
            );
            return;
        };
        let Some(ask) = slot.permissions.finish(id) else {
            return;
        };
        match ask.stage {
            // Its recorder finds it over and closes the card.
            Stage::Recording => {}
            Stage::Waiting => self.close(ask.key, false),
            Stage::Replying(decision) => {
                let ours = data["reply"] == decision;
                if !ours {
                    tracing::warn!(
                        code = "permission_answered_elsewhere",
                        session = session_id,
                        ask = id,
                        decision,
                        "opencode closed a permission request with another answer than ours"
                    );
                }
                self.close(ask.key, ours);
            }
        }
    }

    /// Confirms a card's reply, or closes the card. Detached, because the end of the session must not stop it.
    fn close(&self, key: Option<AskKey>, delivered: bool) {
        if let (Some(key), Some(broker)) = (key, self.permissions.clone()) {
            tokio::spawn(async move {
                match delivered {
                    true => broker.delivered(&key).await,
                    false => broker.cancel(&key).await,
                }
            });
        }
    }
}

pub(super) fn left_open(session_id: &str, ask: &Value) {
    tracing::info!(
        code = "permission_left_open",
        session = session_id,
        ask = ask["id"].as_str(),
        "an opencode permission request waits until its turn is known"
    );
}

impl SessionSlot {
    /// The effect of the call behind an ask; an ask for an outside folder has that of the tool that caused it.
    fn ask_effect(&self, ask: &Value) -> ToolEffect {
        match ask["action"].as_str() {
            Some("external_directory") => {
                let name = ask["source"]["id"]
                    .as_str()
                    .and_then(|call| self.tool_name(call));
                name.map_or(ToolEffect::Other, |name| effect_of(&name))
            }
            Some(action) => effect_of(action),
            None => ToolEffect::Other,
        }
    }
}

pub(super) fn effect_of(tool: &str) -> ToolEffect {
    match tool {
        "read" | "grep" | "glob" | "list" => ToolEffect::Read,
        "edit" | "write" | "patch" => ToolEffect::Write,
        // `shell` since 2.x; `bash` is its older name.
        "shell" | "bash" => ToolEffect::Execute,
        _ => ToolEffect::Other,
    }
}

/// The files an ask names. None at all unless every one is an absolute path, so that a partial list never passes for the whole.
pub(super) fn paths_of(ask: &Value) -> Vec<PathBuf> {
    // Every other action names patterns, commands or addresses, which may look like a path.
    if !matches!(
        ask["action"].as_str(),
        Some("read" | "edit" | "write" | "patch")
    ) {
        return Vec::new();
    }
    let resources = ask["resources"].as_array().map(Vec::as_slice);
    resources
        .unwrap_or_default()
        .iter()
        .map(|resource| {
            let path = resource
                .as_str()
                .filter(|path| !path.contains(['*', '?']))?;
            Some(PathBuf::from(path)).filter(|path| path.is_absolute())
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// What the owner is shown: the request without its ids.
fn input_of(ask: &Value) -> String {
    let shown: serde_json::Map<_, _> = ["action", "resources", "metadata", "message"]
        .into_iter()
        .filter(|field| !ask[field].is_null())
        .map(|field| (field.to_owned(), ask[field].clone()))
        .collect();
    Value::Object(shown).to_string()
}
