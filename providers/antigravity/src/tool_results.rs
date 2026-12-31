//! How each tool call of the running turn ended, pieced together from the agent's partial updates.

use akort_providers::pool::ToolResultEvent;

use super::*;

/// The calls reported for the running turn, by `toolCallId`.
#[derive(Default)]
pub(super) struct ToolBook(HashMap<String, ToolState>);

struct ToolState {
    name: String,
    ended: bool,
    /// The last `content` seen: an update names only what changed, so the final one may leave it out.
    content: Option<ContentText>,
    raw_output: Option<String>,
}

#[derive(Default)]
struct ContentText {
    text: String,
    /// Parts that are not text, such as diffs and terminals.
    left_out: usize,
}

enum Step {
    Open,
    Ended {
        result: ToolResultEvent,
        left_out: usize,
    },
    Repeated,
    Unknown,
}

impl ToolBook {
    /// Records a call before it is reported, so that its result finds it.
    pub(super) fn called(&mut self, call: &ToolCallEvent) {
        self.0.entry(call.id.clone()).or_insert_with(|| ToolState {
            name: call.name.clone(),
            ended: false,
            content: None,
            raw_output: None,
        });
    }

    pub(super) fn name_of(&self, id: &str) -> Option<&str> {
        self.0.get(id).map(|state| state.name.as_str())
    }

    fn apply(&mut self, id: &str, update: &Value) -> Step {
        let succeeded = match update["status"].as_str() {
            Some("completed") => Some(true),
            Some("failed") => Some(false),
            _ => None,
        };
        let Some(state) = self.0.get_mut(id) else {
            return succeeded.map_or(Step::Open, |_| Step::Unknown);
        };
        if state.ended {
            return succeeded.map_or(Step::Open, |_| Step::Repeated);
        }
        if let Some(parts) = update["content"].as_array() {
            state.content = Some(content_text(parts));
        }
        match &update["rawOutput"] {
            Value::Null => {}
            Value::String(text) => state.raw_output = Some(text.clone()),
            other => state.raw_output = Some(other.to_string()),
        }
        let Some(succeeded) = succeeded else {
            return Step::Open;
        };
        state.ended = true;
        let content = state.content.take().unwrap_or_default();
        let raw_output = state.raw_output.take();
        let output = match content.text.is_empty() {
            true => raw_output.unwrap_or_default(),
            false => content.text,
        };
        Step::Ended {
            result: ToolResultEvent {
                id: id.to_owned(),
                succeeded,
                output,
            },
            left_out: content.left_out,
        }
    }
}

fn content_text(parts: &[Value]) -> ContentText {
    let texts: Vec<&str> = parts
        .iter()
        .filter(|part| part["type"] == "content" && part["content"]["type"] == "text")
        .filter_map(|part| part["content"]["text"].as_str())
        .collect();
    ContentText {
        text: texts.join("\n"),
        left_out: parts.len() - texts.len(),
    }
}

/// Applies a `tool_call` or `tool_call_update` and reports the result once it is final. An unknown id is always dropped: ACP cannot resume a turn of an earlier daemon.
pub(super) async fn report(
    session: &AcpSession,
    attempt: &TurnAttempt,
    observer: &dyn TurnObserver,
    update: &Value,
) {
    let id = update["toolCallId"].as_str().unwrap_or_default();
    let step = session.book.lock().tools.apply(id, update);
    let session_id = &session.external_session_id;
    match step {
        Step::Open => {}
        Step::Ended { result, left_out } => {
            if left_out > 0 {
                tracing::warn!(code = "acp_tool_result_not_text", session = %session_id, call_id = id, left_out, "acp: a tool result holds content that is not text; only its text is reported");
            }
            observer
                .on_tool_result(&session.agent_id, attempt, result)
                .await;
        }
        Step::Repeated => {
            tracing::warn!(code = "tool_result_repeated", session = %session_id, call_id = id, "acp: second result for one call; dropped");
        }
        Step::Unknown => {
            tracing::warn!(code = "tool_result_without_call", session = %session_id, call_id = id, "acp: result for a call this turn never reported; dropped");
        }
    }
}

#[cfg(all(test, unix))]
#[path = "tool_result_tests.rs"]
mod tests;
