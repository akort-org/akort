use chrono::Utc;

use super::UsageCall;

pub(crate) fn call(
    n: u64,
    mission: &str,
    coordinator: bool,
    cost: u64,
    root: Option<u64>,
) -> UsageCall {
    UsageCall {
        event_id: format!("{mission}-call-{n}"),
        mission_id: mission.into(),
        agent_id: "agent".into(),
        role_key: "implementer".into(),
        is_coordinator: coordinator,
        account_key: "acct".into(),
        harness_key: "claude".into(),
        model_key: "sonnet".into(),
        uncached_in_tokens: 10,
        cached_read_tokens: 90,
        output_tokens: 5,
        context_window_tokens: 100,
        cost_micros: Some(cost),
        root_model_cost_micros: root,
        occurred_at: Utc::now(),
        ..Default::default()
    }
}
