use akort_proto::v1;
use chrono::{DateTime, Utc};

use crate::mcp::advisories::SampleSession;
use crate::telemetry::UsageCall;

/// Hex sha256 over the agent, the producing session and its call key, each length-prefixed so a repeat report of one call keeps one id.
pub fn usage_event_id(agent_id: &str, session: &SampleSession, call_key: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let session_gen = session.session_gen.to_string();
    for field in [
        agent_id,
        &session.harness_key,
        &session.provider_key,
        &session.account_key,
        &session_gen,
        call_key,
    ] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    format!("usage:{}", hex::encode(hasher.finalize()))
}

/// The `usage_calls` row for `agent_id`'s `sample`: mission, role and parent from `state`, harness, account and model from the producing session.
#[doc(hidden)]
pub fn usage_call_for(
    state: &crate::DaemonState,
    agent_id: &str,
    sample: &crate::mcp::advisories::UsageSample,
    occurred_at: DateTime<Utc>,
) -> Option<UsageCall> {
    let (session, call) = (sample.session.as_ref()?, sample.call.as_ref()?);
    let agent = state.get::<v1::Agent>(agent_id)?;
    let meta = state.internal.agents.get(agent_id)?;
    Some(UsageCall {
        event_id: crate::harness::pool::usage_event_id(agent_id, session, &call.call_key),
        mission_id: meta.mission_id.clone(),
        agent_id: agent_id.to_owned(),
        parent_agent_id: agent.parent_id.clone(),
        plan_node_id: None,
        is_coordinator: crate::authz::CanonicalRole::parse(&agent.role_key).is_some_and(|role| {
            matches!(
                role,
                crate::authz::CanonicalRole::Root
                    | crate::authz::CanonicalRole::SubCoordinator
                    | crate::authz::CanonicalRole::Lead
            )
        }),
        role_key: agent.role_key.clone(),
        account_key: session.account_key.clone(),
        harness_key: session.harness_key.clone(),
        model_key: call.model_key.clone(),
        uncached_in_tokens: call.uncached_input_tokens,
        cached_read_tokens: call.cached_read_tokens,
        cache_write_5m_tokens: call.cache_write_5m_tokens,
        cache_write_1h_tokens: call.cache_write_1h_tokens,
        output_tokens: call.output_tokens,
        reasoning_tokens: call.reasoning_tokens,
        context_window_tokens: call.context_window_tokens,
        cost_micros: call.cost_micros,
        occurred_at,
        ..UsageCall::default()
    })
}
