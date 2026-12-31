use super::*;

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

#[derive(Default)]
struct ToolCallAssembly {
    id: String,
    name: String,
    arguments: String,
}

/// An OpenAI-compatible `usage` object; `prompt` includes `cached`, `completion` includes `reasoning`.
#[derive(Clone, Copy, Default)]
pub(super) struct StreamUsage {
    pub(super) prompt: u64,
    pub(super) completion: u64,
    cached: u64,
    reasoning: u64,
}

impl StreamUsage {
    fn plus(self, other: Self) -> Self {
        Self {
            prompt: self.prompt.saturating_add(other.prompt),
            completion: self.completion.saturating_add(other.completion),
            cached: self.cached.saturating_add(other.cached),
            reasoning: self.reasoning.saturating_add(other.reasoning),
        }
    }
}

/// A non-streaming `chat.completion` body as one stream chunk: `message` becomes `delta`, tool calls get their index.
pub(super) fn completion_as_chunk(mut completion: Value) -> Value {
    let Some(choice) = completion
        .get_mut("choices")
        .and_then(|choices| choices.get_mut(0))
        .and_then(Value::as_object_mut)
    else {
        return completion;
    };
    let mut message = choice.remove("message").unwrap_or(Value::Null);
    if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (index, call) in calls.iter_mut().enumerate() {
            if let Some(call) = call.as_object_mut() {
                call.insert("index".into(), json!(index));
            }
        }
    }
    if !choice.get("finish_reason").is_some_and(Value::is_string) {
        choice.insert("finish_reason".into(), json!("stop"));
    }
    choice.insert("delta".into(), message);
    completion
}

#[derive(Default)]
pub(super) struct TurnStream {
    text: String,
    tool_calls: BTreeMap<u64, ToolCallAssembly>,
    pub(super) finished: bool,
    pub(super) done: bool,
    /// The current round's usage; earlier tool rounds are folded into `prior_usage`.
    usage: Option<StreamUsage>,
    prior_usage: Option<StreamUsage>,
    /// The last usage any round reported: the size of the context the model last saw, never a sum across rounds.
    pub(super) latest_usage: Option<StreamUsage>,
    round: u32,
    /// Every distinct `model` the server reported executing, in first-seen order; never the requested model.
    reported_models: Vec<String>,
    pub(super) error: Option<String>,
    pub(super) error_signal: Option<Box<ProviderSignal>>,
}

/// The only provider-error reasons local-v1 reports; fixed codes, so provider text never reaches evidence or logs.
#[derive(Clone, Copy)]
enum ErrorReason {
    Credential,
    UnknownModel,
    RateLimited,
    ServerError,
}

impl ErrorReason {
    fn code(self) -> &'static str {
        match self {
            Self::Credential => "local-v1:credential-rejected",
            Self::UnknownModel => "local-v1:unknown-model",
            Self::RateLimited => "local-v1:rate-limited",
            Self::ServerError => "local-v1:server-error",
        }
    }
}

/// Classifies an in-stream `error` object into a fixed reason and its status; the object's text is only matched, never copied.
fn stream_error_reason(error: &Value) -> Option<(ErrorReason, u16)> {
    let tag = format!(
        "{} {}",
        error["type"].as_str().unwrap_or_default(),
        error["code"].as_str().unwrap_or_default()
    )
    .to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| tag.contains(needle));
    let status = [&error["status"], &error["code"]]
        .into_iter()
        .find_map(|value| value.as_u64())
        .and_then(|status| u16::try_from(status).ok());
    if matches!(status, Some(401 | 403)) || has(&["invalid_api_key", "authentication"]) {
        Some((ErrorReason::Credential, status.unwrap_or(401)))
    } else if has(&["model_not_found"]) {
        Some((ErrorReason::UnknownModel, status.unwrap_or(404)))
    } else if status == Some(429) || has(&["rate_limit", "insufficient_quota"]) {
        Some((ErrorReason::RateLimited, 429))
    } else if let Some(status) = status.filter(|status| (500..600).contains(status)) {
        Some((ErrorReason::ServerError, status))
    } else if has(&["server_error", "overloaded"]) {
        Some((ErrorReason::ServerError, 500))
    } else {
        None
    }
}

fn stream_error_signal(reason: ErrorReason, status: u16) -> Box<ProviderSignal> {
    Box::new(ProviderSignal {
        http_status: Some(status),
        credential_rejected: matches!(reason, ErrorReason::Credential),
        unknown_model: matches!(reason, ErrorReason::UnknownModel),
        reason_code: reason.code().to_owned(),
        ..ProviderSignal::default()
    })
}

/// Evidence of a rejected request, from its status and `Retry-After` (delta seconds) only: the body may reflect the bearer.
pub(super) fn rejection_signal(response: &http::Response<Incoming>) -> Option<Box<ProviderSignal>> {
    let status = response.status().as_u16();
    if status != 429 && !(500..600).contains(&status) {
        return None;
    }
    Some(Box::new(ProviderSignal {
        http_status: Some(status),
        retry_after_ms: retry_after_ms(response.headers(), chrono::Utc::now()),
        reason_code: format!("local-v1:http_{status}"),
        ..ProviderSignal::default()
    }))
}

/// `Retry-After` as delta-seconds or an HTTP-date; a header that is present but unusable is never read as absent.
pub(super) fn retry_after_ms(
    headers: &http::HeaderMap,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<u64> {
    let value = headers.get(http::header::RETRY_AFTER)?;
    let Some(text) = value.to_str().ok().map(str::trim) else {
        return Some(UNUSABLE_RETRY_AFTER_MS);
    };
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Some(
            text.parse::<u64>()
                .map_or(UNUSABLE_RETRY_AFTER_MS, |seconds| {
                    seconds.saturating_mul(1_000)
                }),
        );
    }
    match chrono::DateTime::parse_from_rfc2822(text) {
        Ok(at) => Some(u64::try_from((at.to_utc() - now).num_milliseconds()).unwrap_or(0)),
        Err(_) => Some(UNUSABLE_RETRY_AFTER_MS),
    }
}

/// A transport failure of an accepted stream: nothing the provider said, so only the network class applies.
pub(super) fn network_signal(reason: &str) -> Box<ProviderSignal> {
    Box::new(ProviderSignal {
        network_failure: true,
        reason_code: format!("local-v1:{reason}"),
        ..ProviderSignal::default()
    })
}

impl TurnStream {
    /// Starts the response to a tool round: usage and reported models carry over, the round's reply does not.
    pub(super) fn next_round(&mut self) {
        self.prior_usage = self.total_usage();
        self.usage = None;
        self.text.clear();
        self.tool_calls.clear();
        self.finished = false;
        self.done = false;
        self.round += 1;
    }

    pub(super) fn total_usage(&self) -> Option<StreamUsage> {
        match (self.prior_usage, self.usage) {
            (Some(prior), Some(round)) => Some(prior.plus(round)),
            (prior, round) => prior.or(round),
        }
    }

    /// Folds one SSE payload in; returns the text delta and whether tool calls just became final.
    pub(super) fn apply(&mut self, payload: &str) -> (Option<String>, bool) {
        if payload.trim() == "[DONE]" {
            self.done = true;
            return (None, false);
        }
        let Ok(chunk) = serde_json::from_str::<Value>(payload) else {
            self.error = Some("malformed stream chunk".into());
            return (None, false);
        };
        if let Some(error) = chunk.get("error") {
            let reason = stream_error_reason(error);
            self.error_signal = reason.map(|(reason, status)| stream_error_signal(reason, status));
            self.error = Some(match reason {
                Some((reason, status)) => format!("provider error {status} ({})", reason.code()),
                None => "provider stream error".into(),
            });
            return (None, false);
        }
        if let Some(model) = chunk
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
            && !self.reported_models.iter().any(|seen| seen == model)
        {
            self.reported_models.push(model.to_owned());
        }
        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
            let tokens =
                |pointer: &str| usage.pointer(pointer).and_then(Value::as_u64).unwrap_or(0);
            self.usage = Some(StreamUsage {
                prompt: tokens("/prompt_tokens"),
                completion: tokens("/completion_tokens"),
                cached: tokens("/prompt_tokens_details/cached_tokens"),
                reasoning: tokens("/completion_tokens_details/reasoning_tokens"),
            });
            self.latest_usage = self.usage;
        }
        let Some(choice) = chunk["choices"].get(0) else {
            return (None, false);
        };
        let delta = &choice["delta"];
        let text = delta["content"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        if let Some(text) = &text {
            self.text.push_str(text);
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            let entry = self
                .tool_calls
                .entry(call["index"].as_u64().unwrap_or(0))
                .or_default();
            if let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) {
                entry.id = id.to_owned();
            }
            if let Some(name) = call["function"]["name"].as_str() {
                entry.name.push_str(name);
            }
            if let Some(arguments) = call["function"]["arguments"].as_str() {
                entry.arguments.push_str(arguments);
            }
        }
        let finishes = choice["finish_reason"].as_str().is_some() && !self.finished;
        if finishes {
            self.finished = true;
        }
        (text, finishes)
    }

    /// The attempt's call evidence, primary (with tokens, first reported model or empty) last; each further model a
    /// zero-token call so a final chunk never erases an earlier substitution (F560). Empty without usage or a model.
    pub(super) fn call_usages(&self, call_key: &str) -> Vec<CallUsage> {
        let usage = self.total_usage();
        if usage.is_none() && self.reported_models.is_empty() {
            return Vec::new();
        }
        let usage = usage.unwrap_or_default();
        let mut calls: Vec<CallUsage> = self
            .reported_models
            .iter()
            .enumerate()
            .skip(1)
            .map(|(index, model)| CallUsage {
                call_key: format!("{call_key}#model-{index}"),
                model_key: model.clone(),
                ..CallUsage::default()
            })
            .collect();
        calls.push(CallUsage {
            call_key: call_key.to_owned(),
            model_key: self.reported_models.first().cloned().unwrap_or_default(),
            uncached_input_tokens: usage.prompt.saturating_sub(usage.cached),
            cached_read_tokens: usage.cached,
            output_tokens: usage.completion,
            reasoning_tokens: usage.reasoning,
            ..CallUsage::default()
        });
        calls
    }

    pub(super) fn tool_call_events(&self, turn_id: &str) -> Result<Vec<ToolCallEvent>, String> {
        self.tool_calls
            .iter()
            .map(|(index, call)| {
                if call.name.is_empty() {
                    return Err(format!("tool call at index {index} has no name"));
                }
                Ok(ToolCallEvent {
                    id: match (call.id.is_empty(), self.round) {
                        (false, _) => call.id.clone(),
                        (true, 0) => format!("call_{turn_id}_{index}"),
                        (true, round) => format!("call_{turn_id}_r{round}_{index}"),
                    },
                    name: call.name.clone(),
                    arguments_json: if call.arguments.is_empty() {
                        "{}".into()
                    } else {
                        call.arguments.clone()
                    },
                })
            })
            .collect()
    }

    pub(super) fn assistant_message(&self, tool_calls: &[ToolCallEvent]) -> Option<Value> {
        if self.text.is_empty() && tool_calls.is_empty() {
            return None;
        }
        let mut message = json!({ "role": "assistant", "content": self.text });
        if !tool_calls.is_empty() {
            message["tool_calls"] = tool_calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": { "name": call.name, "arguments": call.arguments_json },
                    })
                })
                .collect();
        }
        Some(message)
    }
}
