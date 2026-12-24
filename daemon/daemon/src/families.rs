use akort_proto::v1;

use crate::error::{Rejection, gate_blocked};
use crate::state::DaemonState;

pub const WAITING_ON_CROSS_FAMILY_QUOTA: &str = "waiting_on_cross_family_quota";

/// Rejects a reviewer route in the same model family as the author agent's pinned route.
pub fn check_cross_family(
    state: &DaemonState,
    author_agent_id: &str,
    reviewer_harness_key: &str,
    reviewer_model_key: &str,
) -> Result<(), Rejection> {
    let Some(author) = state
        .get::<v1::Pin>(author_agent_id)
        .and_then(|pin| pin.route.as_ref())
    else {
        return Ok(());
    };
    if family_of(&author.harness_key, &author.model_key)
        == family_of(reviewer_harness_key, reviewer_model_key)
    {
        let reference = v1::Ref {
            kind: WAITING_ON_CROSS_FAMILY_QUOTA.to_owned(),
            id: author_agent_id.to_owned(),
            ..Default::default()
        };
        return Err(gate_blocked(reference, 1));
    }
    Ok(())
}

/// Pure model-family key used for cross-family review and rotation caps.
pub fn family_of(harness_key: &str, model_key: &str) -> String {
    let model = model_key.to_ascii_lowercase();
    let harness = harness_key.to_ascii_lowercase();
    let o_series = model
        .strip_prefix('o')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    if model.starts_with("claude") || model == "anthropic" {
        "anthropic".to_owned()
    } else if model.starts_with("gpt") || o_series || model.starts_with("codex") {
        "openai".to_owned()
    } else if model.starts_with("gemini") {
        "google".to_owned()
    } else if model.starts_with("qwen") {
        "qwen".to_owned()
    } else if harness.starts_with("claude") || harness == "anthropic" {
        "anthropic".to_owned()
    } else if harness.starts_with("codex") {
        "openai".to_owned()
    } else if harness == "local-v1" {
        format!("local:{model}")
    } else {
        model
    }
}

/// Effective rotation windows, not vendor maxima: Claude stays at 200k per 07:30 (190k hard cap) although ~1M was observed (ROI:98);
/// the GPT entries use the ROI:32 long-context price tier (272k) as a conservative lower bound. Unknown models get the 200k cliff.
pub fn context_window_for(_harness_key: &str, model_key: &str) -> u64 {
    let model = model_key.to_ascii_lowercase();
    if model.starts_with("claude") {
        200_000
    } else if model.starts_with("gpt-6.2-sol") || model.starts_with("gpt-5.4") {
        272_000
    } else {
        200_000
    }
}
