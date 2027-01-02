use super::*;

const TURN_LIST_PAGE: u32 = 25;
const TURN_LIST_PAGES: usize = 8;
const MESSAGES_KEPT: usize = 1024;

pub(super) fn ack_id(thread_id: &str, turn_id: &str) -> String {
    format!("codex:{thread_id}:{turn_id}")
}

/// `turn_id` as the thread lists it, newest first, within the bounded recent history.
pub(super) async fn find_turn(
    conn: &Conn,
    thread_id: &str,
    turn_id: &str,
) -> Result<Option<Value>, RpcError> {
    let mut cursor = Value::Null;
    for _ in 0..TURN_LIST_PAGES {
        let page = conn
            .request(
                "thread/turns/list",
                json!({
                    "threadId": thread_id,
                    "itemsView": "notLoaded",
                    "limit": TURN_LIST_PAGE,
                    "cursor": cursor,
                }),
            )
            .await?;
        let found = page
            .get("data")
            .and_then(Value::as_array)
            .and_then(|turns| {
                turns
                    .iter()
                    .find(|turn| str_at(turn, "/id") == Some(turn_id))
            });
        if let Some(turn) = found {
            return Ok(Some(turn.clone()));
        }
        match str_at(&page, "/nextCursor") {
            Some(next) => cursor = json!(next),
            None => return Ok(None),
        }
    }
    Ok(None)
}

fn turn_input(turn: &TurnRequest) -> Value {
    let mut input = Vec::new();
    if let Some(replay) = &turn.replay {
        input.push(json!({ "type": "text", "text": render_replay(replay) }));
    }
    input.push(json!({ "type": "text", "text": turn.text }));
    Value::Array(input)
}

pub(super) async fn deliver(
    session: Arc<Session>,
    turn: TurnRequest,
) -> Result<TurnAccepted, PoolError> {
    let _delivery = session.delivery.lock().await;
    let intent_key = &turn.attempt.intent_key;
    {
        let book = session.core.book.lock();
        if let Some(delivered) = book.delivered.get(intent_key) {
            return Ok(delivered.accepted.clone());
        }
        if book.uncertain.contains(intent_key) {
            return Err(PoolError::Launch(format!(
                "codex: delivery of {intent_key} has an unknown outcome; reconcile it"
            )));
        }
        if let Some(reason) = &book.closed {
            return Err(PoolError::Launch(format!(
                "codex: session closed: {reason}"
            )));
        }
    }
    let mut params = json!({
        "threadId": session.core.thread_id,
        "input": turn_input(&turn),
        "clientUserMessageId": intent_key,
    });
    if let Some(effort) = &session.effort {
        params["effort"] = json!(effort);
    }
    let started = session
        .instance
        .handle
        .conn
        .request("turn/start", params)
        .await;
    let turn_id = match started {
        Ok(started) => str_at(&started, "/turn/id").map(str::to_owned),
        Err(RpcError::Lost(detail)) => {
            session
                .core
                .book
                .lock()
                .uncertain
                .insert(intent_key.clone());
            return Err(RpcError::Lost(detail).into_pool("turn/start"));
        }
        Err(error) => {
            let signal = match &error {
                RpcError::Rejected(_, message, data) => rejection_signal(message, data.as_ref()),
                _ => None,
            };
            if let (Some(signal), Some(observer)) = (&signal, &session.observer) {
                observer
                    .on_provider_error(&session.core.agent_id, &turn.attempt, signal.clone())
                    .await;
            }
            // An error response to turn/start is the host refusing it: the turn never started.
            let error = error.into_pool("turn/start");
            return Err(match signal {
                Some(signal) => PoolError::Refused {
                    error: Box::new(error),
                    signal: Box::new(signal),
                },
                None => error,
            });
        }
    };
    let Some(turn_id) = turn_id else {
        session
            .core
            .book
            .lock()
            .uncertain
            .insert(intent_key.clone());
        return Err(PoolError::Launch(
            "codex: turn/start answered without a turn id".into(),
        ));
    };
    let accepted = TurnAccepted {
        runtime_ack_id: ack_id(&session.core.thread_id, &turn_id),
    };
    {
        let mut book = session.core.book.lock();
        book.delivered.insert(
            intent_key.clone(),
            Delivered {
                attempt: turn.attempt.clone(),
                accepted: accepted.clone(),
                turn_id: turn_id.clone(),
                cancel_requested: false,
                settled: false,
            },
        );
        // A session that closed meanwhile cannot claim the turn; it stays open until its outcome is proven.
        session.events.control(Inbound::Claim(
            turn_id,
            turn.attempt.clone(),
            ClaimOrigin::Delivered,
        ));
    }
    Ok(accepted)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shown {
    /// It began here and has sent no text yet.
    Nothing,
    Streamed,
    /// Its text came at its end; what follows repeats it, and only after a restart is shown again, which is better than lost.
    Whole,
}

pub(super) struct LiveTurn {
    pub(super) attempt: TurnAttempt,
    pub(super) origin: ClaimOrigin,
    /// Tool calls seen this turn by item id, and whether their result was reported.
    pub(super) tools: HashMap<String, bool>,
    /// How far each agent message of this turn has reached the chat, by item id.
    pub(super) messages: HashMap<String, Shown>,
    pub(super) usage: Option<Value>,
    /// Sum of every model call's `last` breakdown this turn.
    pub(super) calls: CallUsage,
}

impl LiveTurn {
    fn new(attempt: TurnAttempt, origin: ClaimOrigin) -> Self {
        Self {
            attempt,
            origin,
            tools: HashMap::new(),
            messages: HashMap::new(),
            usage: None,
            calls: CallUsage::default(),
        }
    }

    /// Records how far message `id` got. Only a new one may make others forgotten, the finished ones first, since twice is better than lost.
    pub(super) fn note(&mut self, agent_id: &str, id: &str, shown: Shown) {
        if let Some(known) = self.messages.get_mut(id) {
            *known = shown;
            return;
        }
        if self.messages.len() >= MESSAGES_KEPT {
            self.messages.retain(|_, shown| *shown == Shown::Nothing);
        }
        if self.messages.len() >= MESSAGES_KEPT {
            tracing::warn!(code = "codex_messages_forgotten", agent_id, turn_id = %self.attempt.turn_id, count = self.messages.len(), "too many unfinished messages in one turn; those that codex sends whole may be missing");
            self.messages.clear();
        }
        self.messages.insert(id.to_owned(), shown);
    }

    /// Adds `last` only when the thread's cumulative total advanced past what was already counted.
    pub(super) fn add_call(&mut self, core: &Core, usage: &Value) {
        let total = u64_at(usage, "/total/totalTokens");
        {
            let mut counted = core.counted_total.lock();
            if total <= *counted {
                return;
            }
            *counted = total;
        }
        let input = u64_at(usage, "/last/inputTokens");
        let cached = u64_at(usage, "/last/cachedInputTokens");
        let calls = &mut self.calls;
        calls.uncached_input_tokens += input.saturating_sub(cached);
        calls.cached_read_tokens += cached;
        calls.output_tokens += u64_at(usage, "/last/outputTokens");
        calls.reasoning_tokens += u64_at(usage, "/last/reasoningOutputTokens");
        calls.context_window_tokens = u64_at(usage, "/modelContextWindow");
    }
}

/// Applies a session's inbound events in order, reporting each to the observer under its claimed attempt.
pub(super) async fn pump(
    core: Arc<Core>,
    inbound: Arc<Inbox>,
    observer: Option<Arc<dyn TurnObserver>>,
) {
    let observer = observer.as_deref();
    let mut turns: HashMap<String, LiveTurn> = HashMap::new();
    let mut orphans: VecDeque<(String, Value, usize)> = VecDeque::new();
    let mut orphan_bytes = 0usize;
    let mut unclaimed = Unclaimed::default();
    while let Some(message) = inbound.recv().await {
        match message {
            Inbound::Claim(turn_id, attempt, origin) => {
                unclaimed.claimed(&turn_id);
                turns.insert(turn_id.clone(), LiveTurn::new(attempt, origin));
                let (held, kept): (VecDeque<_>, VecDeque<_>) =
                    orphans.drain(..).partition(|(id, ..)| *id == turn_id);
                orphans = kept;
                orphan_bytes = orphans.iter().map(|(.., size)| size).sum();
                for (_, event, _) in held {
                    apply(&core, &mut turns, &turn_id, &event, observer).await;
                }
            }
            Inbound::Event(event, size) => {
                let Some(turn_id) = str_at(&event, "/params/turnId")
                    .or_else(|| str_at(&event, "/params/turn/id"))
                    .map(str::to_owned)
                else {
                    continue;
                };
                if turns.contains_key(&turn_id) {
                    apply(&core, &mut turns, &turn_id, &event, observer).await;
                } else {
                    unclaimed.saw(&core, &turn_id, &event);
                    orphan_bytes += size;
                    orphans.push_back((turn_id, event, size));
                    while orphans.len() > ORPHAN_EVENTS_KEPT || orphan_bytes > core.orphan_bytes_max
                    {
                        let Some((.., dropped)) = orphans.pop_front() else {
                            break;
                        };
                        orphan_bytes -= dropped;
                    }
                }
            }
            Inbound::Closed { reason, remote } => {
                core.book.lock().closed = Some(reason.clone());
                inbound.close();
                while let Some(late) = inbound.try_recv() {
                    if let Inbound::Claim(turn_id, attempt, origin) = late {
                        turns.insert(turn_id, LiveTurn::new(attempt, origin));
                    }
                }
                // A closed stream says nothing about the turn: only a host seen exiting ends it.
                let host_gone = match (&core.host, remote && !turns.is_empty()) {
                    (Some(proof), true) => proof.exited().await,
                    _ => false,
                };
                if !host_gone {
                    if !turns.is_empty() {
                        tracing::warn!(%reason, open = turns.len(), "codex stream closed with the host still running; turns stay open for reattach");
                    }
                    return;
                }
                for (turn_id, live) in turns.drain() {
                    let outcome = match settle(&core, &turn_id) {
                        true => TurnOutcome::Cancelled,
                        false => TurnOutcome::Failed(reason.clone()),
                    };
                    if let Some(observer) = observer {
                        observer
                            .on_turn_settled(&core.agent_id, &live.attempt, outcome)
                            .await;
                    }
                }
                return;
            }
        }
    }
}

pub(super) fn cancel_requested(core: &Core, turn_id: &str) -> bool {
    core.book
        .lock()
        .delivered
        .values()
        .any(|delivered| delivered.turn_id == turn_id && delivered.cancel_requested)
}

/// Marks `turn_id` settled before it is reported; returns whether a cancel was requested for it.
pub(super) fn settle(core: &Core, turn_id: &str) -> bool {
    let mut book = core.book.lock();
    let delivered = book
        .delivered
        .values_mut()
        .find(|delivered| delivered.turn_id == turn_id);
    delivered.is_some_and(|delivered| {
        delivered.settled = true;
        delivered.cancel_requested
    })
}

pub(super) fn settled(core: &Core, intent_key: &str) -> bool {
    core.book
        .lock()
        .delivered
        .get(intent_key)
        .is_some_and(|delivered| delivered.settled)
}
