use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnStatus {
    InProgress,
    Completed,
    Interrupted,
    Failed,
}

/// The turn's status when codex named one this adapter knows; anything else proves nothing.
pub(super) fn turn_status(turn: &Value) -> Option<TurnStatus> {
    match str_at(turn, "/status")? {
        "inProgress" => Some(TurnStatus::InProgress),
        "completed" => Some(TurnStatus::Completed),
        "interrupted" => Some(TurnStatus::Interrupted),
        "failed" => Some(TurnStatus::Failed),
        _ => None,
    }
}

/// The terminal outcome the turn proves, or `None` while it runs or its status is unknown.
pub(super) fn turn_outcome(turn: &Value, cancelled: bool) -> Option<TurnOutcome> {
    match turn_status(turn)? {
        TurnStatus::InProgress => None,
        TurnStatus::Interrupted => Some(TurnOutcome::Cancelled),
        TurnStatus::Failed => Some(TurnOutcome::Failed(
            str_at(turn, "/error/message")
                .unwrap_or("codex turn failed")
                .to_owned(),
        )),
        TurnStatus::Completed if cancelled => Some(TurnOutcome::Cancelled),
        TurnStatus::Completed => Some(TurnOutcome::Completed),
    }
}

/// The classified provider evidence of a failed turn, if codex attributed the failure to the provider.
pub(super) fn turn_signal(turn: &Value) -> Option<ProviderSignal> {
    match turn_status(turn) {
        Some(TurnStatus::Failed) => provider_signal(turn.get("error")?, chrono::Utc::now()),
        _ => None,
    }
}

/// The provider evidence in a JSON-RPC error's structured `data`, if the host attached any.
pub(super) fn rejection_signal(message: &str, data: Option<&Value>) -> Option<ProviderSignal> {
    let info = data?
        .get("codexErrorInfo")
        .or_else(|| data?.get("codex_error_info"))?;
    provider_signal(
        &json!({ "message": message, "codexErrorInfo": info }),
        chrono::Utc::now(),
    )
}

pub(super) fn provider_signal(
    error: &Value,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<ProviderSignal> {
    let (kind, status) = match error.get("codexErrorInfo")? {
        Value::String(kind) => (kind.as_str(), None),
        Value::Object(info) => {
            let (kind, detail) = info.iter().next()?;
            let status = detail
                .get("httpStatusCode")
                .and_then(Value::as_u64)
                .and_then(|status| u16::try_from(status).ok());
            (kind.as_str(), status)
        }
        _ => return None,
    };
    let wait = retry_hint(str_at(error, "/message").unwrap_or_default());
    let mut signal = ProviderSignal {
        reason_code: format!("codex:{kind}"),
        ..ProviderSignal::default()
    };
    match kind {
        "usageLimitExceeded"
        | "sessionBudgetExceeded"
        | "apiKeySpendLimitExceeded"
        | "projectSpendLimitExceeded"
        | "organizationSpendLimitExceeded" => {
            signal.http_status = Some(429);
            signal.retry_after_ms = wait;
            signal.resets_at = wait.and_then(|ms| {
                now.checked_add_signed(chrono::Duration::milliseconds(i64::try_from(ms).ok()?))
            });
            signal.quota_window = Some(match wait {
                Some(ms) if ms <= FIVE_HOURS_MS => QuotaWindowKind::FiveHour,
                _ => QuotaWindowKind::Weekly,
            });
        }
        "rateLimitExceeded" => {
            signal.http_status = Some(429);
            signal.retry_after_ms = wait;
            signal.quota_window = Some(QuotaWindowKind::Burst);
        }
        "serverOverloaded" => signal.http_status = Some(529),
        "internalServerError" => signal.http_status = Some(500),
        "unauthorized" => {
            signal.http_status = Some(401);
            signal.credential_rejected = true;
        }
        "modelNotFound" => signal.unknown_model = true,
        "httpConnectionFailed"
        | "responseStreamConnectionFailed"
        | "responseStreamDisconnected"
        | "responseTooManyFailedAttempts" => {
            signal.http_status = status;
            signal.network_failure = status.is_none();
        }
        _ => return None,
    }
    Some(signal)
}

const FIVE_HOURS_MS: u64 = 5 * 3_600_000;

/// The wait codex's message names after "in", such as "in 2 days 3 hours 5 minutes" or "in 20s", in milliseconds.
pub(super) fn retry_hint(message: &str) -> Option<u64> {
    let lower = message.to_ascii_lowercase();
    let mut words = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .skip_while(|word| *word != "in")
        .skip(1)
        .peekable();
    let mut total: Option<u64> = None;
    while let Some(word) = words.next() {
        let digits = word
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(word.len());
        if digits == 0 {
            continue;
        }
        // An oversized count saturates, so the wait reads as unusable rather than absent.
        let count = word[..digits]
            .parse::<u64>()
            .unwrap_or(akort_providers::descriptor::UNUSABLE_RETRY_AFTER_MS);
        let attached = digits < word.len();
        let unit = match attached {
            true => &word[digits..],
            false => words.peek().copied().unwrap_or_default(),
        };
        let unit_ms: u64 = match unit {
            "d" | "day" | "days" => 86_400_000,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000,
            _ => continue,
        };
        if !attached {
            words.next();
        }
        total = Some(
            total
                .unwrap_or(0)
                .saturating_add(count.saturating_mul(unit_ms)),
        );
    }
    total
}

pub(super) fn changed_lines(diff: &str) -> u64 {
    diff.lines()
        .filter(|line| {
            (line.starts_with('+') && !line.starts_with("+++"))
                || (line.starts_with('-') && !line.starts_with("---"))
        })
        .count() as u64
}

fn tool_call(item: &Value) -> Option<ToolCallEvent> {
    let id = str_at(item, "/id")?.to_owned();
    let (name, arguments) = match str_at(item, "/type")? {
        "commandExecution" => (
            "shell".to_owned(),
            json!({ "command": item.get("command"), "cwd": item.get("cwd") }),
        ),
        "mcpToolCall" => (
            format!(
                "mcp__{}__{}",
                str_at(item, "/server").unwrap_or_default(),
                str_at(item, "/tool").unwrap_or_default()
            ),
            item.get("arguments").cloned().unwrap_or(Value::Null),
        ),
        "dynamicToolCall" => (
            str_at(item, "/tool").unwrap_or_default().to_owned(),
            item.get("arguments").cloned().unwrap_or(Value::Null),
        ),
        "fileChange" => (
            "apply_patch".to_owned(),
            json!({ "changes": item.get("changes") }),
        ),
        _ => return None,
    };
    Some(ToolCallEvent {
        id,
        name,
        arguments_json: arguments.to_string(),
    })
}

/// Text parts as they are, any other part as its JSON.
fn content_text(parts: Option<&Value>) -> String {
    let parts = parts.and_then(Value::as_array).into_iter().flatten();
    let texts: Vec<String> = parts
        .map(
            |part| match (str_at(part, "/type"), str_at(part, "/text")) {
                (Some("text" | "inputText"), Some(text)) => text.to_owned(),
                _ => part.to_string(),
            },
        )
        .collect();
    texts.join("\n")
}

/// Whether a finished tool item succeeded, and its output; `None` for the item types [`tool_call`] does not report.
fn tool_outcome(item: &Value) -> Option<(bool, String)> {
    let completed = str_at(item, "/status") == Some("completed");
    Some(match str_at(item, "/type")? {
        "commandExecution" => (
            completed && item.get("exitCode").and_then(Value::as_i64) == Some(0),
            str_at(item, "/aggregatedOutput")
                .unwrap_or_default()
                .to_owned(),
        ),
        "mcpToolCall" => (
            completed,
            str_at(item, "/error/message").map_or_else(
                || content_text(item.pointer("/result/content")),
                str::to_owned,
            ),
        ),
        "dynamicToolCall" => (completed, content_text(item.get("contentItems"))),
        // A patch item carries no output of its own.
        "fileChange" => (completed, String::new()),
        _ => return None,
    })
}

/// Reports a finished tool item once: first its call if this turn never showed it, then its result.
async fn finish_tool(
    agent_id: &str,
    turn_id: &str,
    live: &mut LiveTurn,
    item: &Value,
    observer: &dyn TurnObserver,
) {
    let Some((succeeded, output)) = tool_outcome(item) else {
        return;
    };
    let Some(call) = tool_call(item) else {
        tracing::warn!(
            code = "tool_result_without_call",
            turn_id,
            "codex finished a tool item without an id; its result is dropped"
        );
        return;
    };
    let id = call.id.clone();
    match live.tools.insert(id.clone(), true) {
        Some(true) => {
            tracing::warn!(
                code = "tool_result_repeated",
                turn_id,
                call_id = %id,
                "codex finished a tool item twice; the later result is dropped"
            );
            return;
        }
        Some(false) => {}
        None if live.origin == ClaimOrigin::Resumed => tracing::warn!(
            code = "tool_result_of_resumed_turn",
            turn_id,
            call_id = %id,
            "this daemon did not see the tool call start; the ledger decides on its result"
        ),
        None => observer.on_tool_call(agent_id, &live.attempt, call).await,
    }
    let result = ToolResultEvent {
        id,
        succeeded,
        output,
    };
    observer
        .on_tool_result(agent_id, &live.attempt, result)
        .await;
}

pub(super) async fn apply(
    core: &Core,
    turns: &mut HashMap<String, LiveTurn>,
    turn_id: &str,
    event: &Value,
    observer: Option<&dyn TurnObserver>,
) {
    let Some(live) = turns.get_mut(turn_id) else {
        return;
    };
    let agent_id = core.agent_id.as_str();
    let params = event.get("params").unwrap_or(&Value::Null);
    match str_at(event, "/method").unwrap_or_default() {
        "item/agentMessage/delta" => {
            let id = str_at(params, "/itemId").unwrap_or_default();
            let delta = str_at(params, "/delta").filter(|delta| !delta.is_empty());
            if let (Some(observer), Some(delta)) = (observer, delta)
                && live.messages.get(id) != Some(&Shown::Whole)
            {
                live.note(agent_id, id, Shown::Streamed);
                observer.on_text(agent_id, &live.attempt, delta).await;
            }
        }
        "item/started" => {
            if str_at(params, "/item/type") == Some("agentMessage")
                && let Some(id) = str_at(params, "/item/id")
                && !live.messages.contains_key(id)
            {
                live.note(agent_id, id, Shown::Nothing);
            }
            if let (Some(observer), Some(call)) = (observer, params.get("item").and_then(tool_call))
                && !live.tools.contains_key(&call.id)
            {
                live.tools.insert(call.id.clone(), false);
                observer.on_tool_call(agent_id, &live.attempt, call).await;
            }
        }
        "item/completed" => {
            let (Some(observer), Some(item)) = (observer, params.get("item")) else {
                return;
            };
            finish_tool(agent_id, turn_id, live, item, observer).await;
            match str_at(item, "/type") {
                Some("commandExecution") => {
                    let sample = CommandSample {
                        command: str_at(item, "/command").unwrap_or_default().to_owned(),
                        output_bytes: str_at(item, "/aggregatedOutput").map_or(0, |out| out.len())
                            as u64,
                        elapsed: Duration::from_millis(u64_at(item, "/durationMs")),
                    };
                    observer.on_command(agent_id, sample).await;
                }
                // Codex sends some messages whole, as those of its tool for urgent words.
                Some("agentMessage") => {
                    let id = str_at(item, "/id").unwrap_or_default();
                    if let Some(text) = str_at(item, "/text").filter(|text| !text.is_empty())
                        && live.messages.get(id) == Some(&Shown::Nothing)
                    {
                        live.note(agent_id, id, Shown::Whole);
                        let kind = match str_at(item, "/delivery") {
                            Some("async") => "async",
                            Some(_) => "other",
                            None => "whole",
                        };
                        tracing::warn!(
                            code = "codex_text_outside_the_stream",
                            agent_id,
                            turn_id,
                            kind,
                            "codex sent a message without streaming it; it is shown whole"
                        );
                        let text = format!("\n\n{text}\n\n");
                        observer.on_text(agent_id, &live.attempt, &text).await;
                    }
                }
                Some("fileChange") if str_at(item, "/status") == Some("completed") => {
                    let changes = item.get("changes").and_then(Value::as_array);
                    for change in changes.into_iter().flatten() {
                        if let Some(path) = str_at(change, "/path") {
                            let loc = changed_lines(str_at(change, "/diff").unwrap_or_default());
                            observer.on_file_edit(agent_id, path, loc).await;
                        }
                    }
                }
                _ => {}
            }
        }
        "thread/tokenUsage/updated" => {
            if let Some(usage) = params.get("tokenUsage") {
                live.add_call(core, usage);
                live.usage = Some(usage.clone());
            }
        }
        "turn/completed" => {
            let turn = params.get("turn").unwrap_or(&Value::Null);
            let Some(outcome) = turn_outcome(turn, cancel_requested(core, turn_id)) else {
                tracing::warn!(
                    turn_id,
                    "codex ended a turn without a known terminal status; it stays open"
                );
                return;
            };
            let Some(live) = turns.remove(turn_id) else {
                return;
            };
            settle(core, turn_id);
            let Some(observer) = observer else {
                return;
            };
            if let Some(usage) = &live.usage {
                let sample = UsageSample {
                    context_tokens: u64_at(usage, "/last/inputTokens"),
                    cumulative_input_tokens: u64_at(usage, "/total/inputTokens"),
                    elapsed: Duration::from_millis(u64_at(params, "/turn/durationMs")),
                    session: Some(core.identity.clone()),
                    call: Some(CallUsage {
                        call_key: live.attempt.intent_key.clone(),
                        model_key: core.model.lock().clone(),
                        ..live.calls.clone()
                    }),
                };
                let counted = *core.counted_total.lock();
                observer
                    .on_thread_watermark(
                        agent_id,
                        &live.attempt,
                        &core.identity.account_key,
                        &core.thread_id,
                        counted,
                    )
                    .await;
                observer
                    .on_attempt_usage(agent_id, &live.attempt, sample)
                    .await;
            }
            if let Some(signal) = turn_signal(turn) {
                observer
                    .on_provider_error(agent_id, &live.attempt, signal)
                    .await;
            }
            observer
                .on_turn_settled(agent_id, &live.attempt, outcome)
                .await;
        }
        _ => {}
    }
}

pub fn codex_disabled_features(role: Option<CanonicalRole>) -> Vec<&'static str> {
    let mut features = vec!["features.multi_agent"];
    if role.is_some_and(role_is_read_only) {
        features.push("features.apply_patch_freeform");
    }
    features
}
