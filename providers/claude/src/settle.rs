use super::*;

/// The tool calls one attempt reported, so that each gets at most one result.
#[derive(Debug, Default)]
pub(super) struct ToolCalls {
    open: BTreeSet<String>,
    ended: BTreeSet<String>,
    /// An earlier daemon process may have reported calls of this attempt that are unknown here.
    resumed: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum ResultOwner {
    Call,
    /// Only the durable transcript can tell whether this call was reported.
    MaybeBeforeRestart,
    Repeated,
    Unknown,
}

impl ToolCalls {
    pub(super) fn resumed() -> Self {
        Self {
            resumed: true,
            ..Self::default()
        }
    }

    fn called(&mut self, id: &str) {
        if !id.is_empty() && !self.ended.contains(id) {
            self.open.insert(id.to_owned());
        }
    }

    fn end(&mut self, id: &str) -> ResultOwner {
        if self.ended.contains(id) {
            return ResultOwner::Repeated;
        }
        let owner = match (self.open.remove(id), self.resumed && !id.is_empty()) {
            (true, _) => ResultOwner::Call,
            (false, true) => ResultOwner::MaybeBeforeRestart,
            (false, false) => return ResultOwner::Unknown,
        };
        self.ended.insert(id.to_owned());
        owner
    }
}

fn with_tools<T>(
    session: &Session,
    attempt: &TurnAttempt,
    act: impl FnOnce(&mut ToolCalls) -> T,
) -> Option<T> {
    let mut book = session.book.lock();
    book.queue
        .iter_mut()
        .find(|queued| queued.attempt == *attempt)
        .map(|queued| act(&mut queued.tools))
}

/// Records a call of `attempt` before it is reported, so that its result finds it.
pub(super) fn note_tool_call(session: &Session, attempt: &TurnAttempt, id: &str) {
    with_tools(session, attempt, |tools| tools.called(id));
}

/// Reports each `tool_result` block of a `user` message, subagent messages included, as their calls are.
pub(super) async fn report_tool_results(
    session: &Session,
    event: &Value,
    running: Option<&TurnAttempt>,
    observer: Option<&dyn TurnObserver>,
) {
    let Some(observer) = observer else {
        return;
    };
    let blocks = event
        .pointer("/message/content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for block in blocks {
        if str_at(block, "type") != Some("tool_result") {
            continue;
        }
        let id = str_at(block, "tool_use_id").unwrap_or_default();
        let owned = running.and_then(|attempt| {
            with_tools(session, attempt, |tools| tools.end(id)).map(|owner| (attempt, owner))
        });
        let Some((attempt, owner)) = owned else {
            tracing::warn!(code = "claude_tool_result_without_turn", session = %session.external_session_id, call_id = id, "claude tool result with no running turn; not reported");
            continue;
        };
        match owner {
            ResultOwner::Call => {}
            ResultOwner::MaybeBeforeRestart => {
                tracing::warn!(code = "claude_tool_result_call_from_before_restart", session = %session.external_session_id, call_id = id, "claude tool result of a resumed turn whose call this process did not see; the transcript decides");
            }
            ResultOwner::Repeated => {
                tracing::warn!(code = "claude_tool_result_repeated", session = %session.external_session_id, call_id = id, "second claude tool result for one call; not reported");
                continue;
            }
            ResultOwner::Unknown => {
                tracing::warn!(code = "claude_tool_result_without_call", session = %session.external_session_id, call_id = id, "claude tool result for a call this turn never reported; not reported");
                continue;
            }
        }
        let (output, left_out) = result_text(block.get("content"));
        if left_out > 0 {
            tracing::warn!(code = "claude_tool_result_not_text", session = %session.external_session_id, call_id = id, left_out, "claude tool result holds content that is not text; only its text is reported");
        }
        let result = ToolResultEvent {
            id: id.to_owned(),
            succeeded: block.get("is_error").and_then(Value::as_bool) != Some(true),
            output,
        };
        observer
            .on_tool_result(&session.agent_id, attempt, result)
            .await;
    }
}

/// The text of a `tool_result`'s `content`, and how many parts of it were not text.
fn result_text(content: Option<&Value>) -> (String, usize) {
    match content {
        None | Some(Value::Null) => (String::new(), 0),
        Some(Value::String(text)) => (text.clone(), 0),
        Some(Value::Array(parts)) => {
            let texts: Vec<&str> = parts
                .iter()
                .filter(|part| str_at(part, "type") == Some("text"))
                .filter_map(|part| str_at(part, "text"))
                .collect();
            (texts.join("\n"), parts.len() - texts.len())
        }
        Some(_) => (String::new(), 1),
    }
}

/// The real quota window a `rate_limit_event` reports, whatever its status; nothing when it carries no utilization, remaining/limit or rejection.
pub(super) fn parse_rate_limit_telemetry(
    event: &Value,
    measured_at: DateTime<Utc>,
) -> Vec<QuotaWindowSample> {
    let Some(info) = event.get("rate_limit_info") else {
        return Vec::new();
    };
    let window_key = match info.get("rateLimitType").and_then(Value::as_str) {
        Some(kind @ ("five_hour" | "seven_day")) => kind,
        // A per-model sub-window keeps its own key so it never overwrites the overall seven-day window.
        Some(kind)
            if kind.strip_prefix("seven_day_").is_some_and(|model| {
                !model.is_empty()
                    && model
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            }) =>
        {
            kind
        }
        _ => return Vec::new(),
    };
    let number = |name: &str| {
        info.get(name)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
    };
    let used_fraction = match number("utilization") {
        Some(utilization) if utilization >= 0.0 => utilization.min(1.0),
        Some(_) => return Vec::new(),
        None if str_at(info, "status") == Some("rejected") => 1.0,
        None => match (number("remaining"), number("limit")) {
            (Some(remaining), Some(limit)) if limit > 0.0 => {
                (1.0 - remaining / limit).clamp(0.0, 1.0)
            }
            _ => return Vec::new(),
        },
    };
    let resets_at = info
        .get("resetsAt")
        .or_else(|| info.get("resets_at"))
        .and_then(Value::as_i64)
        .and_then(epoch_to_utc);
    vec![QuotaWindowSample {
        window_key: window_key.to_owned(),
        used_fraction,
        resets_at,
        measured_at,
    }]
}

/// Input + cache-read + cache-write of a main-loop assistant message; subagent (sidechain) requests have their own context.
pub(super) fn main_loop_context(event: &Value) -> Option<u64> {
    if is_sidechain(event) {
        return None;
    }
    let usage = event.pointer("/message/usage")?;
    let tokens = |field: &str| usage.get(field).and_then(Value::as_u64).unwrap_or(0);
    Some(
        tokens("input_tokens")
            + tokens("cache_read_input_tokens")
            + tokens("cache_creation_input_tokens"),
    )
}

fn is_sidechain(event: &Value) -> bool {
    event
        .get("parent_tool_use_id")
        .is_some_and(|id| !id.is_null())
        || event.get("isSidechain").and_then(Value::as_bool) == Some(true)
}

/// Folds one stream event into the running attempt's evidence: failures record it, a healthy main-loop event clears it.
pub(super) fn note_evidence(evidence: &mut Evidence, event: &Value) {
    match (str_at(event, "type"), str_at(event, "subtype")) {
        (Some("system"), Some("api_retry")) => {
            evidence.retry_status = event
                .get("error_status")
                .and_then(Value::as_u64)
                .and_then(|status| u16::try_from(status).ok());
            evidence.retry_delay_ms = event.get("retry_delay_ms").and_then(Value::as_u64);
            if let Some(code) = str_at(event, "error") {
                evidence.error_code = Some(code.to_owned());
            }
        }
        (Some("rate_limit_event"), _) => {
            let info = event.get("rate_limit_info");
            let field = |name: &str| info.and_then(|info| info.get(name));
            if field("status").and_then(Value::as_str) == Some("rejected") {
                evidence.rejected_limit = Some(RejectedLimit {
                    resets_at: field("resetsAt")
                        .and_then(Value::as_i64)
                        .and_then(epoch_to_utc),
                    window: match field("rateLimitType").and_then(Value::as_str) {
                        Some("five_hour") => Some(QuotaWindowKind::FiveHour),
                        Some(kind) if kind.starts_with("seven_day") => {
                            Some(QuotaWindowKind::Weekly)
                        }
                        _ => None,
                    },
                });
            } else {
                *evidence = Evidence::default();
            }
        }
        (Some("assistant"), _) => match str_at(event, "error") {
            Some(code) => evidence.error_code = Some(code.to_owned()),
            None if !is_sidechain(event) => *evidence = Evidence::default(),
            None => {}
        },
        _ => {}
    }
}

fn note_model(models: &mut Vec<String>, model: Option<&str>) {
    if let Some(model) = model.filter(|model| !model.is_empty())
        && !models.iter().any(|seen| seen == model)
    {
        models.push(model.to_owned());
    }
}

/// Collects the provider-reported model of an `assistant` or `result` event for the running attempt.
pub(super) fn note_turn_models(models: &mut Vec<String>, event: &Value) {
    match str_at(event, "type") {
        Some("assistant") => note_model(
            models,
            event.pointer("/message/model").and_then(Value::as_str),
        ),
        Some("result") => {
            note_model(models, str_at(event, "model"));
            if let Some(usage) = event.get("modelUsage").and_then(Value::as_object) {
                for model in usage.keys() {
                    note_model(models, Some(model));
                }
            }
        }
        _ => {}
    }
}

/// Epoch seconds, or milliseconds when the value is too large to be seconds.
fn epoch_to_utc(raw: i64) -> Option<DateTime<Utc>> {
    let seconds = if raw > 100_000_000_000 {
        raw / 1000
    } else {
        raw
    };
    DateTime::from_timestamp(seconds, 0)
}

/// Takes every waiting turn whose message `result` names.
fn take_named(session: &Session, result: &Value) -> VecDeque<Queued> {
    let ids = result.get("user_message_uuids").and_then(Value::as_array);
    let named = |queued: &Queued| {
        let id = session.message_id(&queued.attempt.intent_key);
        ids.is_some_and(|ids| ids.iter().any(|named| named.as_str() == Some(&id)))
    };
    let mut book = session.book.lock();
    let (taken, waiting) = std::mem::take(&mut book.queue).into_iter().partition(named);
    book.queue = waiting;
    taken
}

/// A result that names no waiting message: of a turn claude began itself when a command in the background ended, or one nobody can place. It ends no turn of ours, and its tokens count for the agent. A Stop that hit such a turn is not sent again: the message that waits runs to its end, its requests for permission denied, and then counts as stopped.
async fn names_none(
    session: &Session,
    result: &Value,
    usage: Option<(u64, CallUsage)>,
    observer: Option<&dyn TurnObserver>,
) {
    let names = result.get("user_message_uuids").and_then(Value::as_array);
    let names = names.filter(|ids| !ids.is_empty());
    let billed_input = usage.as_ref().map_or(0, |(billed_input, _)| *billed_input);
    let (waiting, call_key, mut sample) = {
        let mut book = session.book.lock();
        book.cumulative_input_tokens += billed_input;
        let waiting = book.queue.front_mut().map(|front| {
            // What failed in that turn, and the models it used, say nothing about the message that waits.
            front.evidence = Evidence::default();
            front.reported_models.clear();
            front.cancel_requested
        });
        // A result of ours that is read again after a restart keeps the key its tokens already have.
        let ours = book.delivered.keys().find(|intent| {
            names.is_some_and(|ids| ids.contains(&json!(session.message_id(intent))))
        });
        let key = ours.cloned();
        let key = key.unwrap_or_else(|| own_key(session, &mut book, result));
        let sample = UsageSample {
            context_tokens: book.context_tokens,
            cumulative_input_tokens: book.cumulative_input_tokens,
            session: Some(session.identity.clone()),
            ..UsageSample::default()
        };
        (waiting, key, sample)
    };
    if let (Some(observer), Some((_, mut call))) = (observer, usage) {
        let mut models = Vec::new();
        note_model(&mut models, Some(session.model.lock().as_str()));
        note_turn_models(&mut models, result);
        (call.call_key, call.model_key) = (call_key, models.into_iter().next().unwrap_or_default());
        sample.call = Some(call);
        observer.on_usage(&session.agent_id, sample).await;
    }
    let origin = result.get("origin").filter(|origin| !origin.is_null());
    let (kind, subtype) = (
        origin.and_then(|origin| str_at(origin, "kind")),
        str_at(result, "subtype"),
    );
    tracing::warn!(code = "claude_result_of_no_turn", session = %session.external_session_id, subtype, kind, names = names.map_or(0, Vec::len), ?waiting, billed_input, "claude ended a turn that no waiting message began; the chat does not show it");
    if waiting.is_some() && origin.is_none() && names.is_none() {
        // Nothing else would ever end the message, a Stop included; an id we don't know is another message's, and ours still gets its own result.
        end_program(session, Ended::AnswerToNoMessage(PROGRAM)).await;
    }
}

/// The key for the tokens of a turn of claude's own: the id of its `result`. One without gets an id made of its content, the same when it is read again, and a longer one if the one before it was equal.
fn own_key(session: &Session, book: &mut TurnBook, result: &Value) -> String {
    if let Some(id) = str_at(result, "uuid") {
        return format!("own:{id}");
    }
    tracing::warn!(code = "claude_result_without_id", session = %session.external_session_id, "a claude result has no id of its own; it gets one made of its content");
    let made = session.message_id(&result.to_string());
    match book.made_id.starts_with(&made) {
        true => book.made_id.push('+'),
        false => book.made_id = made,
    }
    format!("own:{}", book.made_id)
}

pub(super) async fn settle(
    session: &Session,
    event: &Value,
    subtype: Option<&str>,
    observer: Option<&dyn TurnObserver>,
) {
    let usage = event.get("usage").map(|usage| {
        let tokens = |pointer: &str| usage.pointer(pointer).and_then(Value::as_u64);
        let cache_write = tokens("/cache_creation_input_tokens").unwrap_or(0);
        let call = CallUsage {
            uncached_input_tokens: tokens("/input_tokens").unwrap_or(0),
            cached_read_tokens: tokens("/cache_read_input_tokens").unwrap_or(0),
            // Without claude's per-TTL split every write is the default 5m ephemeral cache.
            cache_write_5m_tokens: tokens("/cache_creation/ephemeral_5m_input_tokens")
                .unwrap_or(cache_write),
            cache_write_1h_tokens: tokens("/cache_creation/ephemeral_1h_input_tokens").unwrap_or(0),
            output_tokens: tokens("/output_tokens").unwrap_or(0),
            ..CallUsage::default()
        };
        (
            call.uncached_input_tokens + cache_write + call.cached_read_tokens,
            call,
        )
    });
    let mut named = take_named(session, event);
    let Some(mut settled) = named.pop_front() else {
        return names_none(session, event, usage, observer).await;
    };
    // One turn answered them all: a Stop of one ended them all, and its tokens stand with the first.
    settled.cancel_requested |= named.iter().any(|also| also.cancel_requested);
    let (next_cancelled, samples, evidence) = {
        let mut book = session.book.lock();
        let evidence = std::mem::take(&mut settled.evidence);
        let mut models = std::mem::take(&mut settled.reported_models);
        let session_model = session.model.lock().clone();
        if !session_model.is_empty() && !models.iter().any(|seen| seen == &session_model) {
            models.push(session_model);
        }
        let elapsed = Duration::from_millis(
            event
                .get("duration_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        );
        let samples = if usage.is_some() || !models.is_empty() {
            if let Some((billed_input, _)) = &usage {
                book.cumulative_input_tokens += billed_input;
            }
            let (context_tokens, cumulative_input_tokens) =
                (book.context_tokens, book.cumulative_input_tokens);
            let mut samples: Vec<UsageSample> = models
                .iter()
                .enumerate()
                .skip(1)
                .map(|(idx, model)| UsageSample {
                    context_tokens,
                    cumulative_input_tokens,
                    elapsed,
                    session: Some(session.identity.clone()),
                    call: Some(CallUsage {
                        call_key: format!("{}#model-{idx}", settled.attempt.intent_key),
                        model_key: model.clone(),
                        ..CallUsage::default()
                    }),
                })
                .collect();
            let call = usage.map(|(_, call)| call).unwrap_or_default();
            samples.push(UsageSample {
                context_tokens,
                cumulative_input_tokens,
                elapsed,
                session: Some(session.identity.clone()),
                call: Some(CallUsage {
                    call_key: settled.attempt.intent_key.clone(),
                    model_key: models.first().cloned().unwrap_or_default(),
                    ..call
                }),
            });
            samples
        } else {
            Vec::new()
        };
        let next_cancelled = book.queue.front().is_some_and(|next| next.cancel_requested);
        (next_cancelled, samples, evidence)
    };
    if next_cancelled && let Err(error) = send_interrupt(session).await {
        tracing::warn!(session = %session.external_session_id, %error, "could not interrupt a cancelled turn");
    }
    let Some(observer) = observer else {
        return;
    };
    for sample in samples {
        observer
            .on_attempt_usage(&session.agent_id, &settled.attempt, sample)
            .await;
    }
    let failed = event.get("is_error").and_then(Value::as_bool) == Some(true)
        || subtype.is_some_and(|subtype| subtype != "success");
    if !settled.cancel_requested
        && let Some(signal) = provider_signal(event, &evidence)
    {
        observer
            .on_provider_error(&session.agent_id, &settled.attempt, signal)
            .await;
    }
    let outcome = match (settled.cancel_requested, failed) {
        (true, _) => TurnOutcome::Cancelled,
        (false, true) => TurnOutcome::Failed(
            failure_text(event)
                .or_else(|| subtype.map(str::to_owned))
                .unwrap_or_else(|| "claude turn failed".to_owned()),
        ),
        (false, false) => TurnOutcome::Completed,
    };
    for ended in std::iter::once(settled).chain(named) {
        observer
            .on_turn_settled(&session.agent_id, &ended.attempt, outcome.clone())
            .await;
    }
}

const NETWORK_MARKERS: [&str; 7] = [
    "econnreset",
    "econnrefused",
    "enotfound",
    "etimedout",
    "connection error",
    "unable to connect",
    "request timed out",
];

/// The failed `result`'s message: `result`, else the SDK's `errors[]`.
fn failure_text(event: &Value) -> Option<String> {
    let text = str_at(event, "result")
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    text.or_else(|| {
        let errors: Vec<&str> = event
            .get("errors")
            .and_then(Value::as_array)?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        (!errors.is_empty()).then(|| errors.join("; "))
    })
}

/// The HTTP status an SDK assistant error code stands for.
fn code_status(code: &str) -> Option<u16> {
    match code {
        "rate_limit" => Some(429),
        "authentication_failed" => Some(401),
        "billing_error" => Some(402),
        "oauth_org_not_allowed" | "account_on_hold" => Some(403),
        "model_not_found" => Some(404),
        "invalid_request" => Some(400),
        "server_error" => Some(500),
        _ => None,
    }
}

/// Whether claude named a refusal of the login itself; a 403 alone may only refuse this request.
fn login_rejected(status: Option<u16>, code: Option<&str>) -> bool {
    status == Some(401)
        || matches!(
            code,
            Some(
                "authentication_failed"
                    | "oauth_org_not_allowed"
                    | "account_on_hold"
                    | "billing_error"
            )
        )
}

/// The provider evidence behind a failed `result`, structured fields first and message text last; `None` for failures claude itself reports (turn limits, tool errors).
fn provider_signal(event: &Value, evidence: &Evidence) -> Option<ProviderSignal> {
    if event.get("is_error").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let text = failure_text(event).unwrap_or_default();
    let code = evidence.error_code.as_deref();
    let status = event
        .get("api_error_status")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
        .or_else(|| code.and_then(code_status))
        .or(evidence.retry_status)
        .or_else(|| api_error_status(&text));
    let mut signal = ProviderSignal {
        http_status: status,
        retry_after_ms: evidence.retry_delay_ms,
        credential_rejected: login_rejected(status, code),
        unknown_model: code == Some("model_not_found"),
        invalid_route: code == Some("invalid_request"),
        ..ProviderSignal::default()
    };
    if matches!(status, None | Some(429)) {
        let limit = evidence.rejected_limit.as_ref();
        let reset = limit
            .and_then(|limit| limit.resets_at)
            .map(|at| (at, limit.and_then(|limit| limit.window)))
            .or_else(|| usage_limit_reset(&text).map(|at| (at, Some(QuotaWindowKind::FiveHour))));
        if limit.is_some() || reset.is_some() {
            signal.http_status = Some(429);
            if let Some((resets_at, window)) = reset {
                signal.resets_at = Some(resets_at);
                signal.quota_window = window;
            }
            "claude:rate_limit".clone_into(&mut signal.reason_code);
            return Some(signal);
        }
    }
    match status {
        Some(status) => signal.reason_code = format!("claude:{status}"),
        None => {
            let lowered = text.to_ascii_lowercase();
            if !NETWORK_MARKERS
                .iter()
                .any(|marker| lowered.contains(marker))
            {
                return None;
            }
            signal.network_failure = true;
            "claude:network".clone_into(&mut signal.reason_code);
        }
    }
    Some(signal)
}

/// The status of claude's `API Error: <status> …` result text.
fn api_error_status(text: &str) -> Option<u16> {
    let rest = text.strip_prefix("API Error: ")?;
    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok()
}

/// The reset instant of claude's `Claude AI usage limit reached|<epoch seconds>` result text.
fn usage_limit_reset(text: &str) -> Option<DateTime<Utc>> {
    let (head, epoch) = text.split_once('|')?;
    head.contains("usage limit reached")
        .then(|| DateTime::from_timestamp(epoch.trim().parse().ok()?, 0))?
}

pub(super) fn str_at<'v>(value: &'v Value, field: &str) -> Option<&'v str> {
    value.get(field).and_then(Value::as_str)
}
