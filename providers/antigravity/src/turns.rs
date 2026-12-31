use super::*;

pub(super) async fn forward_update(conn: &Conn, params: &Value) {
    let Some(session_id) = params["sessionId"].as_str() else {
        return;
    };
    let update = &params["update"];
    // A complete config snapshot, kept for any session this connection knows even before it is registered.
    match update["sessionUpdate"].as_str() {
        Some("config_option_update") => return conn.record_reported_model(session_id, update),
        Some("agent_message_chunk" | "agent_thought_chunk" | "tool_call" | "tool_call_update") => {
            conn.observe_output(session_id)
        }
        _ => {}
    }
    let Some(session) = conn.session(session_id) else {
        return;
    };
    let Some(observer) = &conn.observer else {
        return;
    };
    let Some(attempt) = session.book.lock().running.clone() else {
        return;
    };
    match update["sessionUpdate"].as_str() {
        Some("agent_message_chunk") => {
            if let Some(text) = update["content"]["text"].as_str() {
                observer.on_text(&session.agent_id, &attempt, text).await;
            }
        }
        Some("tool_call") => {
            let call = ToolCallEvent {
                id: update["toolCallId"].as_str().unwrap_or_default().to_owned(),
                name: update["title"].as_str().unwrap_or_default().to_owned(),
                arguments_json: update
                    .get("rawInput")
                    .map_or_else(|| "{}".to_owned(), Value::to_string),
            };
            session.book.lock().tools.called(&call);
            observer
                .on_tool_call(&session.agent_id, &attempt, call)
                .await;
            tool_results::report(&session, &attempt, observer.as_ref(), update).await;
        }
        Some("tool_call_update") => {
            tool_results::report(&session, &attempt, observer.as_ref(), update).await;
        }
        _ => {}
    }
}

/// Records `attempt`'s outcome, takes it off the queue and withdraws its open asks; `true` only for the call that settles it, which must then [`announce`] it.
pub(super) fn finish(
    conn: &Arc<Conn>,
    session: &AcpSession,
    attempt: &TurnAttempt,
    evidence: Evidence,
) -> bool {
    let (settled_now, asks) = {
        let mut book = session.book.lock();
        let before = book.queue.len();
        book.queue
            .retain(|queued| queued.attempt.intent_key != attempt.intent_key);
        let mut asks = Vec::new();
        if book.running.as_ref() == Some(attempt) {
            book.running = None;
            book.tools = ToolBook::default();
            asks = permissions::take_open(&mut book);
        }
        if let Some(delivered) = book.delivered.get_mut(&attempt.intent_key) {
            delivered.evidence.get_or_insert(evidence);
        }
        (book.queue.len() != before, asks)
    };
    permissions::withdraw(conn, asks);
    session.settled.notify_waiters();
    settled_now
}

pub(super) async fn announce(
    conn: &Conn,
    session: &AcpSession,
    attempt: &TurnAttempt,
    outcome: TurnOutcome,
) {
    if let Some(observer) = &conn.observer {
        observer
            .on_turn_settled(&session.agent_id, attempt, outcome)
            .await;
    }
}

/// Settles every still-queued attempt, for a session being removed.
pub(super) async fn settle_all(conn: &Arc<Conn>, session: &AcpSession, outcome: TurnOutcome) {
    let pending: Vec<TurnAttempt> = session
        .book
        .lock()
        .queue
        .iter()
        .map(|queued| queued.attempt.clone())
        .collect();
    for attempt in pending {
        if finish(conn, session, &attempt, Evidence::Unproven) {
            announce(conn, session, &attempt, outcome.clone()).await;
        }
    }
}

/// Runs one session's prompts in delivery order, and alone settles the running one; ACP allows one prompt in flight per session.
pub(super) async fn pump(
    conn: Arc<Conn>,
    session: Arc<AcpSession>,
    mut prompts: mpsc::UnboundedReceiver<Prompt>,
) {
    while let Some(Prompt {
        attempt,
        id,
        blocks,
    }) = prompts.recv().await
    {
        let started = {
            let _progress = session.progress.lock().await;
            let cancelled = {
                let mut book = session.book.lock();
                let cancelled = book
                    .queue
                    .iter()
                    .find(|queued| queued.attempt == attempt)
                    .is_none_or(|queued| queued.cancel_requested);
                if !cancelled {
                    book.running = Some(attempt.clone());
                }
                cancelled
            };
            match cancelled {
                true => None,
                false => Some(
                    conn.start_request(
                        &id,
                        Call::Prompt {
                            session_id: session.external_session_id.clone(),
                        },
                        "session/prompt",
                        json!({ "sessionId": session.external_session_id, "prompt": blocks }),
                    )
                    .await,
                ),
            }
        };
        let answered = match started {
            None => {
                if finish(&conn, &session, &attempt, Evidence::NeverSent) {
                    announce(&conn, &session, &attempt, TurnOutcome::Cancelled).await;
                }
                continue;
            }
            Some(Ok(answer)) => answer.await.map_err(|_| {
                PoolError::Launch("acp: host closed during session/prompt".to_owned())
            }),
            Some(Err(error)) => Err(error),
        };
        let (answered, models) = match answered {
            Ok(Reply { outcome, models }) => (Ok(outcome), models),
            Err(error) => (Err(error), Vec::new()),
        };
        let (outcome, signal, from_agent) = match answered {
            Ok(Ok(result)) => {
                let outcome = match result["stopReason"].as_str() {
                    Some("cancelled") => TurnOutcome::Cancelled,
                    Some("refusal") => TurnOutcome::Failed("agent refused the prompt".into()),
                    Some(_) => TurnOutcome::Completed,
                    None => TurnOutcome::Failed("session/prompt returned no stopReason".into()),
                };
                (outcome, None, true)
            }
            Ok(Err(failure)) => {
                let (signal, from_agent) = match &failure {
                    RpcFailure::Rejected(error) => (rpc_signal(error), true),
                    RpcFailure::Lost(_) => (None, false),
                };
                let error = failure.into_pool("session/prompt");
                (TurnOutcome::Failed(error.to_string()), signal, from_agent)
            }
            Err(error) => (TurnOutcome::Failed(error.to_string()), None, false),
        };
        let unsettled = session
            .book
            .lock()
            .queue
            .iter()
            .any(|queued| queued.attempt == attempt);
        if let (true, true, Some(observer)) = (unsettled, from_agent, &conn.observer) {
            for (index, model_key) in models.into_iter().enumerate() {
                let call_key = match index {
                    0 => attempt.intent_key.clone(),
                    _ => format!("{}#{index}", attempt.intent_key),
                };
                let sample = UsageSample {
                    session: Some(session.identity.clone()),
                    call: Some(CallUsage {
                        call_key,
                        model_key,
                        ..CallUsage::default()
                    }),
                    ..UsageSample::default()
                };
                observer
                    .on_attempt_usage(&session.agent_id, &attempt, sample)
                    .await;
            }
        }
        if let (true, Some(signal), Some(observer)) = (unsettled, signal, &conn.observer) {
            observer
                .on_provider_error(&session.agent_id, &attempt, signal)
                .await;
        }
        let settled_now = {
            let _progress = session.progress.lock().await;
            let evidence = match from_agent {
                true => Evidence::Provider(outcome.clone()),
                false => Evidence::Unproven,
            };
            finish(&conn, &session, &attempt, evidence)
        };
        if settled_now {
            announce(&conn, &session, &attempt, outcome).await;
        }
    }
}

/// The provider evidence in an agent's JSON-RPC error, if it attributes the failure to the provider.
pub(super) fn rpc_signal(error: &Value) -> Option<ProviderSignal> {
    let data = &error["data"];
    let status = [
        &data["httpStatus"],
        &data["statusCode"],
        &data["status"],
        &data["code"],
        &error["code"],
    ]
    .into_iter()
    .find_map(|value| {
        value
            .as_u64()
            .and_then(|status| u16::try_from(status).ok())
            .filter(|status| (100..600).contains(status))
    });
    let tag = [
        &data["status"],
        &data["reason"],
        &data["type"],
        &data["errorType"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .unwrap_or_default();
    let message = [&error["message"], &data["message"]]
        .into_iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    let retry_after_ms = [&data["retryAfterMs"], &data["retry_after_ms"]]
        .into_iter()
        .find_map(Value::as_u64)
        .or_else(|| {
            let seconds = data["retryAfter"].as_f64()?;
            (seconds.is_finite() && seconds >= 0.0).then(|| (seconds * 1000.0).round() as u64)
        })
        .or_else(|| wait_ms(&format!("in {}", data["retryDelay"].as_str()?)))
        .or_else(|| wait_ms(&message));
    provider_signal(
        &Failure {
            source: "acp",
            status,
            tag,
            message: &message,
            retry_after_ms,
        },
        chrono::Utc::now(),
    )
}

/// The model an agent says a session runs, from a `session/new`/`session/load` result or a `config_option_update`:
/// the `model` select config option, else the legacy `models.currentModelId`.
pub(super) fn provider_model(state: &Value) -> Option<String> {
    let named = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned)
    };
    state
        .get("configOptions")
        .and_then(Value::as_array)
        .and_then(|options| {
            options.iter().find(|option| {
                (option["id"] == "model" || option["category"] == "model")
                    && option["type"] == "select"
            })
        })
        .and_then(|option| named(&option["currentValue"]))
        .or_else(|| {
            state
                .get("models")
                .and_then(|models| models.get("currentModelId"))
                .and_then(named)
        })
}

pub(super) fn prompt_blocks(turn: &TurnRequest) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(2);
    if let Some(replay) = &turn.replay {
        blocks.push(json!({ "type": "text", "text": render_replay(replay) }));
    }
    blocks.push(json!({ "type": "text", "text": turn.text }));
    blocks
}
