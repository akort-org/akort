//! Claude's permission asks: read from its output, decided by the broker, answered on its stdin.

use akort_providers::permission::{
    AskKey, PermissionAsk, PermissionBroker, Recorded, ToolEffect, Verdict,
};
use tokio::task::AbortHandle;

use super::*;

pub(super) const REPLY_TAG_PREFIX: &str = "__akort_permission:";

/// Proof of origin, because `--strict-mcp-config` leaves no other MCP server.
const AKORT_TOOL_PREFIX: &str = "mcp__akort__";

const NO_TURN: &str = "no turn is running, so nothing can be approved";
const NO_BROKER: &str = "this session has no way to ask the owner";
const NO_TOOL_NAME: &str = "the request does not name a tool";
#[cfg(unix)]
const RESTARTED: &str = "Akort restarted before this could run; make the same call again";

/// Whom a session reports to and whom it asks.
#[derive(Clone, Default)]
pub(super) struct Wiring {
    pub(super) observer: Option<Arc<dyn TurnObserver>>,
    pub(super) permissions: Option<Arc<dyn PermissionBroker>>,
}

/// The asks of one session and the tasks that answer them.
pub(super) struct Permissions {
    wiring: Wiring,
    pub(super) session_gen: i64,
    asks: Mutex<Asks>,
}

#[derive(Default)]
struct Asks {
    /// The session was stopped, replaced or closed; nothing may be sent any more.
    retired: bool,
    open: BTreeMap<String, OpenAsk>,
    /// Asks the shim already held a reply to when this session was reattached.
    answered: BTreeSet<String>,
    #[cfg(unix)]
    earlier: Option<Earlier>,
    missing_broker_logged: bool,
}

struct OpenAsk {
    key: Option<AskKey>,
    withdrawn: bool,
    task: AbortHandle,
}

/// Replies an earlier daemon process sent, by ask, as the shim's `Welcome` reports them.
#[cfg(unix)]
#[derive(Default)]
pub(super) struct EarlierReplies {
    pub(super) acked_seq: u64,
    pub(super) written: BTreeSet<String>,
    pub(super) queued: BTreeSet<String>,
    pub(super) failed: BTreeMap<String, String>,
}

#[cfg(unix)]
struct Earlier {
    acked_seq: u64,
    written: BTreeSet<String>,
    queued: Vec<(String, StdinWaiter)>,
    failed: BTreeMap<String, String>,
}

impl Permissions {
    pub(super) fn new(wiring: Wiring, session_gen: i64) -> Self {
        Self {
            wiring,
            session_gen,
            asks: Mutex::default(),
        }
    }

    /// Registers a waiter for each queued reply, so it must run before the shim's reader starts.
    #[cfg(unix)]
    pub(super) fn resumed(
        wiring: Wiring,
        session_gen: i64,
        replies: EarlierReplies,
        pending: &mut PendingStdinAcks,
    ) -> Self {
        let answered = replies
            .written
            .iter()
            .chain(&replies.queued)
            .chain(replies.failed.keys())
            .cloned()
            .collect();
        let queued = replies
            .queued
            .into_iter()
            .map(|ask_ref| {
                let waiter = pending.wait_for(reply_tag(&ask_ref));
                (ask_ref, waiter)
            })
            .collect();
        let earlier = Earlier {
            acked_seq: replies.acked_seq,
            written: replies.written,
            queued,
            failed: replies.failed,
        };
        Self {
            wiring,
            session_gen,
            asks: Mutex::new(Asks {
                answered,
                earlier: Some(earlier),
                ..Asks::default()
            }),
        }
    }

    /// Ends every wait for the owner and lets no further reply out.
    pub(super) fn retire(&self) {
        let open = {
            let mut asks = self.asks.lock();
            asks.retired = true;
            std::mem::take(&mut asks.open)
        };
        for ask in open.into_values() {
            ask.task.abort();
        }
    }

    /// Whether the ask is not to be handled: known already, or read by a session that is over.
    fn skips(&self, ask_ref: &str) -> bool {
        let asks = self.asks.lock();
        asks.retired || asks.open.contains_key(ask_ref) || asks.answered.contains(ask_ref)
    }

    #[cfg(all(test, unix))]
    pub(super) fn open_asks(&self) -> usize {
        self.asks.lock().open.len()
    }

    fn may_send(&self, ask_ref: &str) -> bool {
        let asks = self.asks.lock();
        !asks.retired && asks.open.get(ask_ref).is_some_and(|ask| !ask.withdrawn)
    }

    fn finish(&self, ask_ref: &str) {
        self.asks.lock().open.remove(ask_ref);
    }

    fn missing_broker(&self, session: &Session) -> Recorded {
        let logged = std::mem::replace(&mut self.asks.lock().missing_broker_logged, true);
        if !logged {
            tracing::error!(
                code = "permission_broker_missing",
                session = %session.external_session_id,
                "claude adapter has no permission broker; every ask of this session is denied"
            );
        }
        denied(NO_BROKER)
    }
}

fn denied(reason: &str) -> Recorded {
    Recorded::Decided(Verdict::Deny {
        reason: reason.to_owned(),
    })
}

fn reply_tag(ask_ref: &str) -> String {
    format!("{REPLY_TAG_PREFIX}{ask_ref}")
}

/// Runs `work` as the session's own task for one ask, unless the session is over or the ask has one.
fn start(
    session: &Session,
    ask_ref: &str,
    key: Option<AskKey>,
    work: impl Future<Output = ()> + Send + 'static,
) {
    // Spawned under the lock, so the task cannot finish before its entry exists.
    let mut asks = session.permissions.asks.lock();
    if asks.retired || asks.open.contains_key(ask_ref) {
        return;
    }
    let task = tokio::spawn(work).abort_handle();
    asks.open.insert(
        ask_ref.to_owned(),
        OpenAsk {
            key,
            withdrawn: false,
            task,
        },
    );
}

/// Handles a control frame claude sent; `false` if `event` is something else. Waits for the broker's `record` only.
pub(super) async fn on_control(
    session: &Arc<Session>,
    event: &Value,
    stream_seq: Option<u64>,
) -> bool {
    match str_at(event, "type") {
        Some("control_request") => on_request(session, event, stream_seq).await,
        Some("control_cancel_request") => on_cancel(session, event),
        _ => return false,
    }
    true
}

async fn on_request(session: &Arc<Session>, event: &Value, stream_seq: Option<u64>) {
    let Some(request_id) = event.get("request_id").filter(|id| !id.is_null()) else {
        tracing::warn!(code = "claude_control_request_without_id", session = %session.external_session_id, "claude control request without an id cannot be answered");
        return;
    };
    let ask_ref = request_id.to_string();
    if session.permissions.skips(&ask_ref) {
        tracing::info!(session = %session.external_session_id, ask = %ask_ref, "claude request already handled");
        return;
    }
    let request = event.get("request").unwrap_or(&Value::Null);
    let subtype = str_at(request, "subtype").unwrap_or_default();
    if subtype != "can_use_tool" {
        tracing::warn!(code = "claude_control_request_unknown", session = %session.external_session_id, subtype, "claude control request of an unknown kind; answered with an error");
        let frame = json!({
            "type": "control_response",
            "response": {
                "subtype": "error",
                "request_id": request_id,
                "error": format!("Akort does not support the control request {subtype:?}"),
            },
        });
        let (owner, own_ref) = (session.clone(), ask_ref.clone());
        start(session, &ask_ref, None, async move {
            reply(&owner, &own_ref, None, &frame).await;
        });
        return;
    }
    let input = request.get("input").cloned().unwrap_or_else(|| json!({}));
    // Claude answers its turns in order, so an ask belongs to the first one that has not settled.
    let running = session.running_attempt();
    let key = running.map(|attempt| AskKey {
        agent_id: session.agent_id.clone(),
        session_gen: session.permissions.session_gen,
        attempt,
        provider_request_ref: ask_ref.clone(),
    });
    let recorded = match (&key, str_at(request, "tool_name")) {
        (None, tool) => {
            tracing::warn!(code = "permission_without_turn", session = %session.external_session_id, tool, "claude asked for permission while no turn runs; denied");
            denied(NO_TURN)
        }
        (Some(_), None) => {
            tracing::warn!(code = "permission_without_tool", session = %session.external_session_id, "claude asked for permission without naming a tool; denied");
            denied(NO_TOOL_NAME)
        }
        (Some(key), Some(tool)) => match &session.permissions.wiring.permissions {
            None => session.permissions.missing_broker(session),
            Some(broker) => {
                let ask = PermissionAsk {
                    key: key.clone(),
                    stream_seq,
                    tool: tool.to_owned(),
                    effect: effect_of(tool),
                    paths: paths_of(request),
                    input_json: input.to_string(),
                };
                broker.record(ask).await
            }
        },
    };
    let (owner, own_ref, own_key, id) = (
        session.clone(),
        ask_ref.clone(),
        key.clone(),
        request_id.clone(),
    );
    start(session, &ask_ref, key, async move {
        let verdict = match recorded {
            Recorded::Decided(verdict) => verdict,
            Recorded::Waiting(ticket) => ticket.verdict().await,
        };
        let frame = match verdict {
            // The original input goes back unchanged; without it claude would run the call with an empty one.
            Verdict::Allow => success(&id, json!({ "behavior": "allow", "updatedInput": input })),
            Verdict::Deny { reason } => denial(&id, &reason),
            Verdict::Withdrawn => return owner.permissions.finish(&own_ref),
        };
        if reply(&owner, &own_ref, own_key.as_ref(), &frame).await
            && let (Some(broker), Some(key)) = (&owner.permissions.wiring.permissions, &own_key)
        {
            broker.delivered(key).await;
        }
    });
}

/// Claude no longer waits for this ask: nothing is sent, and its card closes.
fn on_cancel(session: &Session, event: &Value) {
    let ask_ref = event.get("request_id").unwrap_or(&Value::Null).to_string();
    let withdrawn = {
        let mut asks = session.permissions.asks.lock();
        asks.open.get_mut(&ask_ref).map(|ask| {
            ask.withdrawn = true;
            ask.key.clone()
        })
    };
    let Some(key) = withdrawn else {
        tracing::debug!(session = %session.external_session_id, ask = %ask_ref, "claude cancelled a request that is not open");
        return;
    };
    if let (Some(key), Some(broker)) = (key, session.permissions.wiring.permissions.clone()) {
        // Detached, because the end of the session must not leave the card open.
        tokio::spawn(async move { broker.cancel(&key).await });
    }
}

fn success(request_id: &Value, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": request_id, "response": response },
    })
}

fn denial(request_id: &Value, reason: &str) -> Value {
    success(request_id, json!({ "behavior": "deny", "message": reason }))
}

/// Sends the reply to one ask and ends its entry; `true` once claude's stdin has it.
async fn reply(session: &Arc<Session>, ask_ref: &str, key: Option<&AskKey>, frame: &Value) -> bool {
    let current = || {
        session.permissions.may_send(ask_ref)
            && key.is_none_or(|key| session.running_attempt().as_ref() == Some(&key.attempt))
    };
    match send_control(session, reply_tag(ask_ref), frame, current).await {
        Ok(true) => {
            session.permissions.finish(ask_ref);
            true
        }
        Ok(false) => {
            tracing::info!(session = %session.external_session_id, ask = %ask_ref, "permission reply not sent: the ask or its turn is over");
            session.permissions.finish(ask_ref);
            false
        }
        Err(reason) => {
            give_up(session, ask_ref, &reason).await;
            false
        }
    }
}

/// A lost reply leaves claude waiting for ever, so its session ends and the turn fails.
async fn give_up(session: &Arc<Session>, ask_ref: &str, reason: &str) {
    // First, because closing the session aborts the task of every ask that is still listed.
    session.permissions.finish(ask_ref);
    #[cfg(unix)]
    if let SessionTransport::Shim(shim) = &session.transport
        && shim.pending_stdin.lock().closed
    {
        // Claude or its shim is gone; the reader closes the session after the output that is still unread.
        return;
    }
    tracing::error!(
        code = "permission_reply_failed",
        session = %session.external_session_id,
        ask = %ask_ref,
        reason,
        "claude did not get the answer to its ask; closing the session"
    );
    end_program(session, Ended::PermissionRequestLost(PROGRAM)).await;
}

/// Ends the open turn, and claude with what it runs in the background.
pub(super) async fn end_program(session: &Session, why: Ended) {
    let observer = session.permissions.wiring.observer.clone();
    session
        .close(why.to_string(), Some(why), observer.as_deref())
        .await;
    match &session.transport {
        SessionTransport::Direct { stdin, child } => {
            // First, because a write that claude does not read holds the lock of its input.
            if let Err(error) = child.lock().await.start_kill() {
                tracing::warn!(code = "claude_stop_signal_failed", session = %session.external_session_id, %error, "could not stop claude");
            }
            stdin.lock().await.take();
        }
        #[cfg(unix)]
        SessionTransport::Shim(shim) => {
            // Without a Term first: once claude itself is gone, the shim no longer looks for what it left running.
            if let Err(error) = shim
                .send_frame(&akort_shim::ClientFrame::AdminShutdown)
                .await
            {
                tracing::warn!(code = "claude_stop_signal_failed", session = %session.external_session_id, %error, "could not stop claude");
            }
        }
    }
}

/// Settles the replies and cards an earlier daemon process left. The resumed turn is tracked by now, and the reader has not started.
#[cfg(unix)]
pub(super) async fn recover(session: &Arc<Session>) {
    let Some(earlier) = session.permissions.asks.lock().earlier.take() else {
        return;
    };
    let broker = session.permissions.wiring.permissions.clone();
    let cards = match &broker {
        Some(broker) => {
            broker
                .outstanding(&session.agent_id, session.permissions.session_gen)
                .await
        }
        None => Vec::new(),
    };
    let mut cards: BTreeMap<String, _> = cards
        .into_iter()
        .map(|card| (card.key.provider_request_ref.clone(), card))
        .collect();

    for ask_ref in &earlier.written {
        if let (Some(card), Some(broker)) = (cards.remove(ask_ref), &broker) {
            confirm(broker.as_ref(), &card.key, card.decision.is_none()).await;
        }
    }
    for (ask_ref, waiter) in earlier.queued {
        let card = cards.remove(&ask_ref);
        let key = card.as_ref().map(|card| card.key.clone());
        let (owner, own_ref, broker) = (session.clone(), ask_ref.clone(), broker.clone());
        start(session, &ask_ref, key, async move {
            let failure = match waiter.await {
                Ok(Ok(_)) => None,
                Ok(Err(reason)) => Some(reason),
                Err(_) => Some("the shim's reader ended".to_owned()),
            };
            if let Some(reason) = failure {
                return give_up(&owner, &own_ref, &reason).await;
            }
            owner.permissions.finish(&own_ref);
            if let (Some(card), Some(broker)) = (card, broker) {
                confirm(broker.as_ref(), &card.key, card.decision.is_none()).await;
            }
        });
    }
    // One failed write closed claude's input for good, so no other card can be answered either.
    if let Some((ask_ref, reason)) = earlier.failed.into_iter().next() {
        let (owner, own_ref) = (session.clone(), ask_ref.clone());
        start(session, &ask_ref, None, async move {
            give_up(&owner, &own_ref, &reason).await;
        });
        return;
    }
    for (ask_ref, card) in cards {
        if card.stream_seq.is_some_and(|seq| seq > earlier.acked_seq) {
            continue;
        }
        let reason = match &card.decision {
            Some(Verdict::Withdrawn) => continue,
            Some(Verdict::Deny { reason }) => reason.clone(),
            Some(Verdict::Allow) | None => RESTARTED.to_owned(),
        };
        tracing::warn!(code = "permission_denied_after_restart", session = %session.external_session_id, ask = %ask_ref, "the input of this ask was lost in a restart; denied");
        let (owner, own_ref, broker) = (session.clone(), ask_ref.clone(), broker.clone());
        let key = card.key.clone();
        start(session, &ask_ref, Some(key), async move {
            let id: Value = match serde_json::from_str(&own_ref) {
                Ok(id) => id,
                Err(error) => {
                    let reason = format!("its recorded id is unreadable: {error}");
                    return give_up(&owner, &own_ref, &reason).await;
                }
            };
            let sent = reply(&owner, &own_ref, Some(&card.key), &denial(&id, &reason)).await;
            // The card closes after the write: closed before it, a second restart would leave claude without any answer.
            if sent && let Some(broker) = broker {
                confirm(broker.as_ref(), &card.key, card.decision.is_none()).await;
            }
        });
    }
}

/// Records that claude has the reply; a card nobody answered closes first.
#[cfg(unix)]
async fn confirm(broker: &dyn PermissionBroker, key: &AskKey, unanswered: bool) {
    if unanswered {
        broker.cancel(key).await;
    }
    broker.delivered(key).await;
}

pub(super) fn effect_of(tool: &str) -> ToolEffect {
    match tool {
        "Read" | "Glob" | "Grep" | "LS" | "NotebookRead" | "WebSearch" | "WebFetch" => {
            ToolEffect::Read
        }
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => ToolEffect::Write,
        "Bash" => ToolEffect::Execute,
        _ if tool.starts_with(AKORT_TOOL_PREFIX) => ToolEffect::AkortTool,
        _ => ToolEffect::Other,
    }
}

/// The absolute paths an ask names. None at all if one is relative, so that a partial list never passes for the whole.
pub(super) fn paths_of(request: &Value) -> Vec<PathBuf> {
    let input = request.get("input").unwrap_or(&Value::Null);
    let named = ["file_path", "notebook_path", "path"]
        .iter()
        .filter_map(|field| str_at(input, field))
        .chain(str_at(request, "blocked_path"));
    let mut paths = Vec::new();
    for path in named.map(PathBuf::from) {
        if !path.is_absolute() {
            return Vec::new();
        }
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths
}
