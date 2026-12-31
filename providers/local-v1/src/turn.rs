use super::*;

/// Signals `true` on drop so `terminate` waits until the stream task and all observer callbacks finish (even on panic).
pub(super) struct TurnDoneGuard(pub(super) tokio::sync::watch::Sender<bool>);

impl Drop for TurnDoneGuard {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

/// What a turn needs to answer its own MCP tool calls and re-POST; absent when the session has no MCP binding.
pub(super) struct ToolLoop {
    pub(super) client: HttpClient,
    pub(super) route: Route,
    pub(super) model: String,
    pub(super) binding: Arc<McpBinding>,
    pub(super) tools: Arc<Toolset>,
    pub(super) max_rounds: usize,
    pub(super) timeout: Duration,
}

impl ToolLoop {
    /// The `tool` message content answering `call`; an unknown name or non-object arguments never reach the gateway.
    async fn run(&self, call: &ToolCallEvent) -> ToolReply {
        let Some(name) = self.tools.mcp_name(&call.name) else {
            return ToolReply::err(error_content(
                "UNKNOWN_TOOL",
                &format!("no tool named {:?} is available", call.name),
            ));
        };
        match serde_json::from_str::<Value>(&call.arguments_json) {
            Ok(arguments @ Value::Object(_)) => self.binding.call_tool(name, arguments).await,
            _ => ToolReply::err(error_content(
                "INVALID_ARGUMENTS",
                "tool arguments must be a JSON object",
            )),
        }
    }
}

/// How a round of the turn ended when it did not hand back tool calls to run.
type RoundEnd = (TurnOutcome, Option<Box<ProviderSignal>>);

pub(super) struct TurnTask {
    pub(super) session: Arc<Session>,
    pub(super) observer: Option<Arc<dyn TurnObserver>>,
    pub(super) attempt: TurnAttempt,
    pub(super) identity: SampleSession,
    pub(super) response: Option<http::Response<Incoming>>,
    pub(super) idle_timeout: Duration,
    pub(super) cancel: oneshot::Receiver<()>,
    /// Set once `cancel` resolved, so it is never polled again.
    pub(super) cancelled: bool,
    pub(super) tool_loop: Option<ToolLoop>,
    pub(super) _done: TurnDoneGuard,
}

impl TurnTask {
    pub(super) async fn run(mut self) {
        let mut stream = TurnStream::default();
        let mut response = self.response.take().expect("turn task runs once");
        let tool_loop = self.tool_loop.take();
        let mut rounds = 0;
        loop {
            let (outcome, signal, tool_events) = self
                .read_round(response, &mut stream, tool_loop.as_ref())
                .await;
            let Some(tool_loop) = tool_loop
                .as_ref()
                .filter(|_| outcome == TurnOutcome::Completed && !tool_events.is_empty())
            else {
                return self.settle(stream, tool_events, outcome, signal).await;
            };
            if rounds >= tool_loop.max_rounds {
                let outcome = TurnOutcome::Failed(format!(
                    "the model kept calling tools past the {} tool round cap",
                    tool_loop.max_rounds
                ));
                return self.settle(stream, tool_events, outcome, None).await;
            }
            rounds += 1;
            let messages = self.run_tools(tool_loop, &stream, &tool_events).await;
            stream.next_round();
            if self.cancel_requested() {
                return self
                    .settle(stream, Vec::new(), TurnOutcome::Cancelled, None)
                    .await;
            }
            response = match self.post_round(tool_loop, &messages).await {
                Ok(response) => response,
                Err((outcome, signal)) => {
                    return self.settle(stream, Vec::new(), outcome, signal).await;
                }
            };
        }
    }

    fn cancel_requested(&mut self) -> bool {
        if !self.cancelled {
            self.cancelled = !matches!(
                self.cancel.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            );
        }
        self.cancelled || *self.session.terminated.borrow()
    }

    /// Runs the round's calls in order and records them with every result, so a cancel midway leaves a valid transcript.
    async fn run_tools(
        &mut self,
        tool_loop: &ToolLoop,
        stream: &TurnStream,
        tool_events: &[ToolCallEvent],
    ) -> Vec<Value> {
        let mut results = Vec::with_capacity(tool_events.len());
        for event in tool_events {
            let content = if self.cancel_requested() {
                error_content("CANCELLED", "the turn was cancelled before this tool ran")
            } else {
                tokio::select! {
                    biased;
                    _ = &mut self.cancel => {
                        self.cancelled = true;
                        error_content("CANCELLED", "the turn was cancelled while this tool ran; it may or may not have taken effect")
                    }
                    reply = tool_loop.run(event) => {
                        if let Some(observer) = &self.observer {
                            observer
                                .on_tool_result(
                                    &self.session.agent_id,
                                    &self.attempt,
                                    ToolResultEvent {
                                        id: event.id.clone(),
                                        succeeded: reply.succeeded,
                                        output: reply.content.clone(),
                                    },
                                )
                                .await;
                        }
                        reply.content
                    }
                }
            };
            results.push(json!({ "role": "tool", "tool_call_id": event.id, "content": content }));
        }
        let mut state = self.session.state.lock().await;
        state
            .transcript
            .extend(stream.assistant_message(tool_events));
        state.transcript.extend(results);
        state.transcript.clone()
    }

    /// The follow-up POST of a tool round; the intent is already accepted, so a failure settles the turn instead of marking it uncertain.
    async fn post_round(
        &mut self,
        tool_loop: &ToolLoop,
        messages: &[Value],
    ) -> Result<http::Response<Incoming>, RoundEnd> {
        let body = completion_body(&tool_loop.model, messages, Some(&tool_loop.tools))
            .map_err(|err| (TurnOutcome::Failed(err.to_string()), None))?;
        let posted = tokio::select! {
            biased;
            _ = &mut self.cancel => {
                self.cancelled = true;
                return Err((TurnOutcome::Cancelled, None));
            }
            posted = post_completion(&tool_loop.client, &tool_loop.route, body, tool_loop.timeout) => posted,
        };
        let response = match posted {
            Ok(response) => response,
            Err(PostFailure::NotSent(err) | PostFailure::MaybeSent(err)) => {
                return Err((
                    TurnOutcome::Failed(format!("tool round request failed: {err}")),
                    Some(network_signal("tool-round-post-failed")),
                ));
            }
        };
        if response.status() != StatusCode::OK {
            let signal = rejection_signal(&response);
            let error = classify_status(response.status());
            return Err((
                TurnOutcome::Failed(format!("tool round rejected: {error}")),
                signal,
            ));
        }
        Ok(response)
    }

    /// Reads one response, SSE or a non-streaming JSON completion, reporting text and tool calls as they become final.
    async fn read_round(
        &mut self,
        mut response: http::Response<Incoming>,
        stream: &mut TurnStream,
        tool_loop: Option<&ToolLoop>,
    ) -> (TurnOutcome, Option<Box<ProviderSignal>>, Vec<ToolCallEvent>) {
        let mut tool_events = Vec::new();
        let json_body = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .trim_start()
                    .to_ascii_lowercase()
                    .starts_with("application/json")
            });
        let ended = if json_body {
            self.read_json(response.into_body(), stream, tool_loop, &mut tool_events)
                .await
        } else {
            self.read_sse(response.body_mut(), stream, tool_loop, &mut tool_events)
                .await
        };
        let (outcome, signal) = match ended {
            Err(end) => end,
            Ok(()) if !stream.finished => (
                TurnOutcome::Failed("stream ended before a finish reason".into()),
                Some(network_signal("stream-truncated")),
            ),
            Ok(()) => (TurnOutcome::Completed, None),
        };
        (outcome, signal, tool_events)
    }

    async fn read_sse(
        &mut self,
        body: &mut Incoming,
        stream: &mut TurnStream,
        tool_loop: Option<&ToolLoop>,
        tool_events: &mut Vec<ToolCallEvent>,
    ) -> Result<(), RoundEnd> {
        let mut sse = SseDecoder::default();
        loop {
            let frame = tokio::select! {
                biased;
                _ = &mut self.cancel => {
                    self.cancelled = true;
                    return Err((TurnOutcome::Cancelled, None));
                }
                frame = tokio::time::timeout(self.idle_timeout, body.frame()) => frame,
            };
            let data = match frame {
                Err(_) => {
                    return Err((
                        TurnOutcome::Failed(format!("stream stalled for {:?}", self.idle_timeout)),
                        Some(network_signal("stream-stalled")),
                    ));
                }
                Ok(None) => return Ok(()),
                Ok(Some(Err(err))) => {
                    return Err((
                        TurnOutcome::Failed(format!("stream read failed: {err}")),
                        Some(network_signal("stream-read-failed")),
                    ));
                }
                Ok(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => data,
                    Err(_) => continue,
                },
            };
            for payload in sse.push(&data) {
                self.fold(stream, &payload, tool_loop, tool_events).await?;
                if stream.done {
                    return Ok(());
                }
            }
        }
    }

    async fn read_json(
        &mut self,
        body: Incoming,
        stream: &mut TurnStream,
        tool_loop: Option<&ToolLoop>,
        tool_events: &mut Vec<ToolCallEvent>,
    ) -> Result<(), RoundEnd> {
        let collected = tokio::select! {
            biased;
            _ = &mut self.cancel => {
                self.cancelled = true;
                return Err((TurnOutcome::Cancelled, None));
            }
            collected = tokio::time::timeout(
                self.idle_timeout,
                Limited::new(body, COMPLETION_JSON_MAX_BYTES).collect(),
            ) => collected,
        };
        let bytes = match collected {
            Err(_) => {
                return Err((
                    TurnOutcome::Failed(format!("response stalled for {:?}", self.idle_timeout)),
                    Some(network_signal("stream-stalled")),
                ));
            }
            Ok(Err(err)) => {
                return Err((
                    TurnOutcome::Failed(format!("response read failed: {err}")),
                    Some(network_signal("stream-read-failed")),
                ));
            }
            Ok(Ok(collected)) => collected.to_bytes(),
        };
        let chunk = match serde_json::from_slice::<Value>(&bytes) {
            Ok(completion) => completion_as_chunk(completion).to_string(),
            Err(_) => {
                return Err((
                    TurnOutcome::Failed("malformed completion body".into()),
                    None,
                ));
            }
        };
        self.fold(stream, &chunk, tool_loop, tool_events).await?;
        stream.done = true;
        Ok(())
    }

    /// Folds one payload in and reports it; tool calls are reported under their MCP name when the gateway serves them.
    async fn fold(
        &self,
        stream: &mut TurnStream,
        payload: &str,
        tool_loop: Option<&ToolLoop>,
        tool_events: &mut Vec<ToolCallEvent>,
    ) -> Result<(), RoundEnd> {
        let agent_id = &self.session.agent_id;
        let (text, finishes) = stream.apply(payload);
        if let Some(error) = stream.error.take() {
            return Err((TurnOutcome::Failed(error), stream.error_signal.take()));
        }
        if let (Some(text), Some(observer)) = (text, &self.observer) {
            observer.on_text(agent_id, &self.attempt, &text).await;
        }
        if finishes {
            let events = stream
                .tool_call_events(&self.attempt.turn_id)
                .map_err(|error| (TurnOutcome::Failed(error), None))?;
            if let Some(observer) = &self.observer {
                for event in &events {
                    let mut seen = event.clone();
                    if let Some(name) =
                        tool_loop.and_then(|tools| tools.tools.mcp_name(&event.name))
                    {
                        seen.name = name.to_owned();
                    }
                    observer.on_tool_call(agent_id, &self.attempt, seen).await;
                }
            }
            *tool_events = events;
        }
        Ok(())
    }

    pub(super) async fn settle(
        &self,
        stream: TurnStream,
        tool_events: Vec<ToolCallEvent>,
        outcome: TurnOutcome,
        signal: Option<Box<ProviderSignal>>,
    ) {
        let usage = stream.total_usage();
        let context = stream.latest_usage.unwrap_or_default();
        let (cumulative, elapsed) = {
            let mut state = self.session.state.lock().await;
            if let Some(message) = stream.assistant_message(&tool_events) {
                state.transcript.push(message);
            }
            if let Some(usage) = usage {
                state.cumulative_input_tokens += usage.prompt;
            }
            (
                state.cumulative_input_tokens,
                self.session.started.elapsed(),
            )
        };
        {
            let mut active = self.session.active.lock();
            if active
                .as_ref()
                .is_some_and(|turn| turn.attempt == self.attempt)
            {
                *active = None;
            }
        }
        let Some(observer) = &self.observer else {
            return;
        };
        let agent_id = &self.session.agent_id;
        for call in stream.call_usages(&self.attempt.intent_key) {
            observer
                .on_attempt_usage(
                    agent_id,
                    &self.attempt,
                    UsageSample {
                        context_tokens: context.prompt + context.completion,
                        cumulative_input_tokens: cumulative,
                        elapsed,
                        session: Some(self.identity.clone()),
                        call: Some(call),
                    },
                )
                .await;
        }
        if let Some(signal) = signal {
            observer
                .on_provider_error(agent_id, &self.attempt, *signal)
                .await;
        }
        observer
            .on_turn_settled(agent_id, &self.attempt, outcome)
            .await;
    }
}
