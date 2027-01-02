use super::*;

/// The stream-json user message; a replacement session's first turn carries its handoff replay ahead of `text`.
pub(super) fn user_message(turn: &TurnRequest, id: &str) -> Vec<u8> {
    let mut content = Vec::new();
    if let Some(replay) = &turn.replay {
        content.push(json!({ "type": "text", "text": render_replay(replay) }));
    }
    content.push(json!({ "type": "text", "text": turn.text }));
    let mut line = json!({
        "type": "user",
        "uuid": id,
        "message": { "role": "user", "content": content },
    })
    .to_string()
    .into_bytes();
    line.push(b'\n');
    line
}

pub(super) fn runtime_ack_id(session_id: &str, intent_key: &str) -> String {
    format!("claude:{session_id}:{intent_key}")
}

pub(super) async fn drain_io_tasks(session: &Session, grace: Duration) {
    let tasks: Vec<_> = session.io_tasks.lock().drain(..).collect();
    for task in tasks {
        let abort = task.abort_handle();
        if tokio::time::timeout(grace, task).await.is_err() {
            abort.abort();
        }
    }
}

/// [`write_line`] that reports in `taken` how many bytes the pipe took, also when it fails.
pub(super) async fn write_counted(
    pipe: &mut ChildStdin,
    line: &[u8],
    taken: &mut usize,
) -> std::io::Result<()> {
    while *taken < line.len() {
        match pipe.write(&line[*taken..]).await? {
            0 => return Err(std::io::ErrorKind::WriteZero.into()),
            written => *taken += written,
        }
    }
    pipe.flush().await
}

async fn write_line(pipe: &mut ChildStdin, line: &[u8]) -> std::io::Result<()> {
    pipe.write_all(line).await?;
    pipe.flush().await
}

pub(super) async fn send_interrupt(session: &Session) -> Result<(), PoolError> {
    let frame = json!({
        "type": "control_request",
        "request_id": uuid::Uuid::now_v7().to_string(),
        "request": { "subtype": "interrupt" },
    });
    let tag = format!("{SHIM_INTERRUPT_TAG_PREFIX}{}", uuid::Uuid::now_v7());
    send_control(session, tag, &frame, || true)
        .await
        .map(|_| ())
        .map_err(|reason| PoolError::Launch(format!("claude: interrupt: {reason}")))
}

/// Writes one control line. `wanted` is asked once the stdin lock is held; `Ok(false)` means it said no.
pub(super) async fn send_control(
    session: &Session,
    tag: String,
    frame: &Value,
    wanted: impl FnOnce() -> bool,
) -> Result<bool, String> {
    #[cfg(not(unix))]
    let _ = tag;
    let mut line = frame.to_string().into_bytes();
    line.push(b'\n');
    match &session.transport {
        SessionTransport::Direct { stdin, .. } => {
            let mut stdin = stdin.lock().await;
            if !wanted() {
                return Ok(false);
            }
            let pipe = stdin.as_mut().ok_or("session stdin closed")?;
            write_line(pipe, &line)
                .await
                .map_err(|error| error.to_string())?;
        }
        #[cfg(unix)]
        SessionTransport::Shim(shim) => {
            let _stdin_guard = shim.stdin_lock.lock().await;
            if !wanted() {
                return Ok(false);
            }
            shim.send_stdin(tag, line)
                .await
                .map_err(|unsent| unsent.reason)?;
        }
    }
    Ok(true)
}

pub(super) async fn drain_stderr(session: Arc<Session>, stderr: tokio::process::ChildStderr) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        tracing::debug!(session = %session.external_session_id, stderr = %redact_bearers(&line), "claude");
        session.note_stderr(&line);
    }
    session
        .last_words
        .send_modify(|words| words.stderr_ended = true);
}

/// Parses claude's stream-json stdout in order, reporting each event for the turn claude is running.
pub(super) async fn read_stream(
    session: Arc<Session>,
    stdout: ChildStdout,
    observer: Option<Arc<dyn TurnObserver>>,
) {
    let mut lines = BufReader::new(stdout).lines();
    let reason = loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => break "claude exited".to_owned(),
            Err(error) => break format!("claude stdout: {error}"),
        };
        session.last_words.send_modify(|words| words.spoke = true);
        let Ok(event) = serde_json::from_str::<Value>(&line) else {
            tracing::debug!(session = %session.external_session_id, line = %redact_bearers(&line), "unparsed claude output");
            continue;
        };
        if !on_control(&session, &event, None).await {
            handle_event(&session, &event, observer.as_deref()).await;
        }
    };
    session
        .last_words
        .send_modify(|words| words.stdout_ended = true);
    session.close(reason, None, observer.as_deref()).await;
}

pub(super) async fn handle_event(
    session: &Session,
    event: &Value,
    observer: Option<&dyn TurnObserver>,
) {
    let running = {
        let mut book = session.book.lock();
        book.queue.front_mut().map(|queued| {
            note_evidence(&mut queued.evidence, event);
            note_turn_models(&mut queued.reported_models, event);
            queued.attempt.clone()
        })
    };
    match (str_at(event, "type"), str_at(event, "subtype")) {
        (Some("system"), Some("init")) => {
            let version = str_at(event, "claude_code_version").unwrap_or("(version unknown)");
            let needed = lowest_version::CLAUDE_CODE;
            if !lowest_version::reached(version, needed) {
                let version: String = version.chars().take(64).collect();
                tracing::error!(code = "claude_too_old", session = %session.external_session_id, version, needed, "ending claude: it does not always say which message it answers");
                let program = PROGRAM;
                return end_program(session, Ended::TooOld { program, needed }).await;
            }
            let reported = str_at(event, "session_id");
            if reported != Some(session.external_session_id.as_str()) {
                tracing::warn!(
                    expected = %session.external_session_id,
                    ?reported,
                    "claude init reported a different session id"
                );
            }
            if let Some(reported) = str_at(event, "model").filter(|model| !model.is_empty()) {
                reported.clone_into(&mut session.model.lock());
            }
        }
        (Some("assistant"), _) => {
            if let Some(context) = main_loop_context(event) {
                session.book.lock().context_tokens = context;
            }
            let (Some(attempt), Some(observer)) = (running, observer) else {
                return;
            };
            let blocks = event
                .pointer("/message/content")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            for block in blocks {
                match str_at(block, "type") {
                    Some("text") => {
                        if let Some(text) = str_at(block, "text") {
                            observer.on_text(&session.agent_id, &attempt, text).await;
                        }
                    }
                    Some("tool_use") => {
                        let call = ToolCallEvent {
                            id: str_at(block, "id").unwrap_or_default().to_owned(),
                            name: str_at(block, "name").unwrap_or_default().to_owned(),
                            arguments_json: block
                                .get("input")
                                .map_or_else(|| "{}".to_owned(), Value::to_string),
                        };
                        note_tool_call(session, &attempt, &call.id);
                        observer
                            .on_tool_call(&session.agent_id, &attempt, call)
                            .await;
                    }
                    _ => {}
                }
            }
        }
        (Some("user"), _) => report_tool_results(session, event, running.as_ref(), observer).await,
        (Some("rate_limit_event"), _) => {
            let windows = parse_rate_limit_telemetry(event, Utc::now());
            if let (false, Some(observer)) = (windows.is_empty(), observer) {
                observer
                    .on_quota_telemetry(&session.identity.account_key, windows)
                    .await;
            }
        }
        (Some("result"), subtype) => settle(session, event, subtype, observer).await,
        _ => {}
    }
}
