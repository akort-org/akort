//! An agent's permission asks: decided by the broker, answered once, and withdrawn with the turn they belong to.

use std::sync::Weak;
use std::sync::atomic::Ordering;

use akort_providers::permission::{AskKey, PermissionAsk, Recorded, ToolEffect, Verdict};

use super::*;

const NO_BROKER: &str = "this session has no way to ask the owner";

/// An ask the agent still waits on. Whoever takes it out of the [`Book`] answers it, so it is answered once.
pub(super) struct OpenAsk {
    id: Value,
    key: AskKey,
    /// Until the broker's `record` returned, only the reader may cancel the card.
    recorded: bool,
    /// Dropped with the ask, which ends the task that waits for the owner.
    _waiting: oneshot::Sender<()>,
}

/// The option ids Akort may choose; `allow_always` is never one, or a grant would outlive a mode change.
struct Choices {
    allow_once: Option<String>,
    reject: Option<String>,
}

impl Choices {
    fn of(params: &Value) -> Self {
        let options = params["options"].as_array().map_or(&[][..], Vec::as_slice);
        let offered = |kind: &str| {
            options
                .iter()
                .filter(|option| option["kind"] == kind)
                .find_map(|option| option["optionId"].as_str())
                .map(str::to_owned)
        };
        Self {
            allow_once: offered("allow_once"),
            reject: offered("reject_once").or_else(|| offered("reject_always")),
        }
    }

    fn rejection(&self) -> Value {
        self.reject.as_deref().map_or_else(cancelled, selected)
    }
}

fn selected(option_id: &str) -> Value {
    json!({ "outcome": "selected", "optionId": option_id })
}

fn cancelled() -> Value {
    json!({ "outcome": "cancelled" })
}

fn answer_to(id: &Value, outcome: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome } })
}

enum Admission {
    Admitted(AskKey, oneshot::Receiver<()>),
    /// The running turn already has its `session/cancel`.
    Cancelled,
    NoTurn,
    Repeated,
}

/// Lists the ask under the running turn, in one step with the check that this turn is not being cancelled.
fn admit(session: &AcpSession, id: &Value) -> Admission {
    let mut book = session.book.lock();
    let Some(attempt) = book.running.clone() else {
        return Admission::NoTurn;
    };
    let ask_ref = id.to_string();
    if book.asks.contains_key(&ask_ref) {
        return Admission::Repeated;
    }
    if book
        .queue
        .iter()
        .any(|queued| queued.attempt == attempt && queued.cancel_requested)
    {
        return Admission::Cancelled;
    }
    let key = AskKey {
        agent_id: session.agent_id.clone(),
        session_gen: session.session_gen,
        attempt,
        provider_request_ref: ask_ref.clone(),
    };
    let (waiting, ended) = oneshot::channel();
    book.asks.insert(
        ask_ref,
        OpenAsk {
            id: id.clone(),
            key: key.clone(),
            recorded: false,
            _waiting: waiting,
        },
    );
    Admission::Admitted(key, ended)
}

/// Handles `session/request_permission`. The reader waits for the broker's `record` only.
pub(super) async fn on_request(conn: &Arc<Conn>, id: Value, params: &Value) {
    let session_id = params["sessionId"].as_str().unwrap_or_default();
    let choices = Choices::of(params);
    let session = conn.session(session_id);
    let admission = session
        .as_deref()
        .map_or(Admission::NoTurn, |session| admit(session, &id));
    let (session, key, ended) = match (session, admission) {
        (Some(session), Admission::Admitted(key, ended)) => (session, key, ended),
        (_, Admission::Repeated) => {
            tracing::warn!(code = "acp_permission_repeated", session = session_id, ask = %id, "acp: the agent repeated an open request; one answer will serve both");
            return;
        }
        (_, Admission::Cancelled) => return answer_detached(conn, id, cancelled()),
        (_, Admission::NoTurn | Admission::Admitted(..)) => {
            tracing::warn!(code = "permission_without_turn", session = session_id, ask = %id, "acp: the agent asked for permission while no turn of this daemon runs; rejected");
            return answer_detached(conn, id, choices.rejection());
        }
    };
    let recorded = match refusal(&session, &choices, &params["toolCall"]) {
        Some(reason) => Recorded::Decided(Verdict::Deny { reason }),
        None => match &conn.permissions {
            Some(broker) => {
                let ask = ask_of(&session, &key, &params["toolCall"]);
                broker.record(ask).await
            }
            None => {
                if !conn.broker_missing_logged.swap(true, Ordering::Relaxed) {
                    tracing::error!(code = "permission_broker_missing", dir = %conn.dir.display(), "acp: this adapter has no permission broker; every ask is rejected");
                }
                Recorded::Decided(Verdict::Deny {
                    reason: NO_BROKER.to_owned(),
                })
            }
        },
    };
    let still_open = session
        .book
        .lock()
        .asks
        .get_mut(&key.provider_request_ref)
        .map(|ask| ask.recorded = true)
        .is_some();
    if !still_open {
        // Withdrawn while it was recorded: the agent has its answer, and the card is closed only now that it exists.
        close_cards(conn, vec![key]);
        return;
    }
    // Weak, so that the task never keeps a session alive that nothing else holds.
    let (conn, session) = (Arc::downgrade(conn), Arc::downgrade(&session));
    tokio::spawn(async move {
        let verdict = match recorded {
            Recorded::Decided(verdict) => verdict,
            Recorded::Waiting(ticket) => tokio::select! {
                verdict = ticket.verdict() => verdict,
                _ = ended => return,
            },
        };
        answer(&conn, &session, &key, &choices, verdict).await;
    });
}

/// Why an ask is rejected without asking anyone.
fn refusal(session: &AcpSession, choices: &Choices, call: &Value) -> Option<String> {
    if choices.allow_once.is_none() {
        tracing::warn!(code = "acp_no_once_option", session = %session.external_session_id, "acp: the agent offers no way to allow this once; rejected");
        return Some("the agent offers no way to allow this once".to_owned());
    }
    if tool_name(session, call).is_none() {
        tracing::warn!(code = "permission_without_tool", session = %session.external_session_id, "acp: the agent asked for permission without naming a tool; rejected");
        return Some("the request does not name a tool".to_owned());
    }
    None
}

/// The title in the ask, else the one its call was reported under.
fn tool_name(session: &AcpSession, call: &Value) -> Option<String> {
    let title = call["title"].as_str().map(str::to_owned);
    title
        .or_else(|| {
            let id = call["toolCallId"].as_str()?;
            session.book.lock().tools.name_of(id).map(str::to_owned)
        })
        .filter(|name| !name.trim().is_empty())
}

fn ask_of(session: &AcpSession, key: &AskKey, call: &Value) -> PermissionAsk {
    let input = match &call["rawInput"] {
        Value::Null => call,
        input => input,
    };
    PermissionAsk {
        key: key.clone(),
        stream_seq: None,
        tool: tool_name(session, call).unwrap_or_default(),
        effect: effect_of(call["kind"].as_str()),
        paths: paths_of(call),
        input_json: input.to_string(),
    }
}

/// Akort's own tools are `Other` too: nothing in an ACP ask proves where a tool comes from.
pub(super) fn effect_of(kind: Option<&str>) -> ToolEffect {
    match kind {
        Some("read" | "search") => ToolEffect::Read,
        Some("edit" | "delete" | "move") => ToolEffect::Write,
        Some("execute") => ToolEffect::Execute,
        _ => ToolEffect::Other,
    }
}

/// None at all if one location is not an absolute path, so that a partial list never passes for the whole.
pub(super) fn paths_of(call: &Value) -> Vec<PathBuf> {
    let locations = call["locations"].as_array().map_or(&[][..], Vec::as_slice);
    locations
        .iter()
        .map(|location| {
            let path = PathBuf::from(location["path"].as_str()?);
            path.is_absolute().then_some(path)
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

async fn answer(
    conn: &Weak<Conn>,
    session: &Weak<AcpSession>,
    key: &AskKey,
    choices: &Choices,
    verdict: Verdict,
) {
    let (Some(conn), Some(session)) = (conn.upgrade(), session.upgrade()) else {
        return;
    };
    let ask_ref = &key.provider_request_ref;
    let decided = verdict != Verdict::Withdrawn;
    let outcome = match verdict {
        Verdict::Allow => choices
            .allow_once
            .as_deref()
            .map_or_else(|| choices.rejection(), selected),
        Verdict::Deny { reason } => {
            // ACP has no field for a reason, so the log is the only place that keeps it.
            tracing::info!(session = %session.external_session_id, ask = %ask_ref, reason, "acp: permission denied");
            choices.rejection()
        }
        Verdict::Withdrawn => cancelled(),
    };
    let Ok(id) = serde_json::from_str::<Value>(ask_ref) else {
        return tracing::error!(code = "acp_permission_id_unreadable", ask = %ask_ref, "acp: a request id is not JSON");
    };
    // Runs with the pipe in hand: a `session/cancel` takes the ask first, so no decision follows it.
    let claim = || {
        let current = conn
            .session(&session.external_session_id)
            .is_some_and(|current| Arc::ptr_eq(&current, &session))
            && conn.closed.lock().is_none();
        let mut book = session.book.lock();
        current
            && book.running.as_ref() == Some(&key.attempt)
            && book.asks.remove(ask_ref).is_some()
    };
    match conn.send_if(&answer_to(&id, outcome), claim).await {
        Ok(true) if decided => {
            if let Some(broker) = &conn.permissions {
                broker.delivered(key).await;
            }
        }
        Ok(true) => {}
        Ok(false) => {
            tracing::info!(session = %session.external_session_id, ask = %ask_ref, "acp: permission reply not sent: the ask or its turn is over");
        }
        Err(error) => {
            tracing::error!(code = "acp_permission_reply_failed", session = %session.external_session_id, ask = %ask_ref, %error, "acp: the agent did not get the answer to its ask");
        }
    }
}

fn answer_detached(conn: &Arc<Conn>, id: Value, outcome: Value) {
    let conn = conn.clone();
    tokio::spawn(async move {
        if let Err(error) = conn.send(&answer_to(&id, outcome)).await {
            tracing::warn!(code = "acp_permission_reply_failed", ask = %id, %error, "acp: could not answer a permission request");
        }
    });
}

/// Every open ask of the running turn, no longer listed; the caller must [`withdraw`] them or answer them itself.
pub(super) fn take_open(book: &mut Book) -> Vec<OpenAsk> {
    std::mem::take(&mut book.asks).into_values().collect()
}

/// Closes the cards of asks that were taken off the book.
pub(super) fn close_cards_of(conn: &Arc<Conn>, asks: &[OpenAsk]) {
    let recorded = asks.iter().filter(|ask| ask.recorded);
    close_cards(conn, recorded.map(|ask| ask.key.clone()).collect());
}

/// Detached, because neither the reader nor the end of a turn may wait for these commits.
fn close_cards(conn: &Arc<Conn>, keys: Vec<AskKey>) {
    let Some(broker) = conn.permissions.clone().filter(|_| !keys.is_empty()) else {
        return;
    };
    tokio::spawn(async move {
        for key in &keys {
            broker.cancel(key).await;
        }
    });
}

/// ACP wants an answer to every request of a cancelled turn; `cancelled` is that answer and decides nothing.
pub(super) fn answer_cancelled(conn: &Arc<Conn>, asks: Vec<OpenAsk>) {
    if conn.closed.lock().is_some() {
        return;
    }
    for ask in asks {
        answer_detached(conn, ask.id, cancelled());
    }
}

/// Ends asks whose turn is over.
pub(super) fn withdraw(conn: &Arc<Conn>, asks: Vec<OpenAsk>) {
    close_cards_of(conn, &asks);
    answer_cancelled(conn, asks);
}

/// Closes the cards an earlier connection left for this session, whose prompt has just been cancelled.
pub(super) async fn close_outstanding(conn: &Arc<Conn>, agent_id: &str, session_gen: i64) {
    let Some(broker) = &conn.permissions else {
        return;
    };
    for card in broker.outstanding(agent_id, session_gen).await {
        let ask_ref = &card.key.provider_request_ref;
        tracing::warn!(code = "permission_cancelled_after_reconnect", agent_id, ask = %ask_ref, "acp: the prompt behind this ask was cancelled after a reconnect");
        broker.cancel(&card.key).await;
        match serde_json::from_str::<Value>(ask_ref) {
            Ok(id) => answer_detached(conn, id, cancelled()),
            Err(error) => {
                tracing::error!(code = "acp_permission_id_unreadable", ask = %ask_ref, %error, "acp: a recorded request id is not JSON; the agent gets no answer to it")
            }
        }
    }
}

#[cfg(all(test, unix))]
#[path = "permissions_tests.rs"]
mod tests;
