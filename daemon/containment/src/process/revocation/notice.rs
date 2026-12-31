//! Tells a person that a revoked lease waits for them, and which sessions they have to check before they confirm.

use akort_daemon_kernel::session;
use akort_proto::v1;

use super::super::holder_agents;
use crate::clock::ts;
use crate::state::ref_id;
use crate::storage::Tx;

/// Logs `lease_release_needs_owner` and leaves a marker in the holder's thread. It never fails the attempt.
pub(super) fn lease_needs_owner(tx: &mut Tx, lease_id: &str, reason: &str) {
    let Some(lease) = tx.get::<v1::Lease>(lease_id).cloned() else {
        return;
    };
    let agents = agents_to_check(tx, lease_id, &lease.holder_id);
    let sessions = sessions_to_check(tx, &agents);
    tracing::warn!(
        code = "lease_release_needs_owner",
        %lease_id,
        holder_id = %lease.holder_id,
        resource_key = %lease.resource_key,
        %reason,
        sessions = %sessions.join("; "),
        "a revoked lease waits for a person to confirm that it is free"
    );
    let known = agents.iter().find_map(|id| tx.get::<v1::Agent>(id));
    let Some(agent) = known.cloned() else {
        return;
    };
    let check = if sessions.is_empty() {
        "No session is on record, so check that nothing still uses it".to_owned()
    } else {
        format!("Check that these no longer use it: {}", sessions.join("; "))
    };
    let resource = &lease.resource_key;
    let label = format!(
        "The lease on {resource} waits for you: {reason}. {check}. Then confirm the release."
    );
    put_marker(tx, &agent, label);
}

/// The agents of the grant first, then a new owner, who may have used the resource too.
fn agents_to_check(tx: &Tx, lease_id: &str, holder_id: &str) -> Vec<String> {
    let state = tx.state();
    let scope = state.internal.lease_scopes.get(lease_id);
    let mut agents = scope
        .map(|scope| scope.granted_agents.clone())
        .unwrap_or_default();
    for agent in holder_agents(state, holder_id) {
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    agents.retain(|id| state.get::<v1::PlanNode>(id).is_none());
    agents
}

/// Every session row in any state: a closed one's host, or what it left behind, may still run.
fn sessions_to_check(tx: &Tx, agents: &[String]) -> Vec<String> {
    let mut named = Vec::new();
    for agent in agents {
        match session::list_for_agent(tx.sql, agent) {
            Ok(handles) => named.extend(handles.iter().map(|handle| {
                let (key, state) = (&handle.key, handle.state.as_str());
                format!(
                    "{} session of {agent} on {} ({state}, {})",
                    key.harness_key,
                    key.account_key,
                    handle.launch_marker.as_str()
                )
            })),
            Err(error) => named.push(format!("every session of {agent} (unreadable: {error})")),
        }
    }
    named
}

fn put_marker(tx: &mut Tx, agent: &v1::Agent, label: String) {
    let newest = match tx.transcripts().max_ordinal(&agent.thread_id) {
        Ok(newest) => newest,
        Err(error) => {
            tracing::warn!(code = "lease_marker_unwritten", thread_id = %agent.thread_id, %error, "the thread cannot be read, so it gets no lease marker");
            return;
        }
    };
    let agents = &tx.internal_ref().agents;
    let turn_id = agents
        .get(&ref_id(&agent.r#ref))
        .map(|meta| meta.turn_id.clone())
        .unwrap_or_default();
    let marker_id = tx.next_id("marker");
    let transcript_id = tx.next_id("transcript");
    tx.put(v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &transcript_id, 1)),
        thread_id: agent.thread_id.clone(),
        turn_id,
        wave_id: agent.wave_id.clone().unwrap_or_default(),
        ordinal: newest + 1,
        occurred_at: Some(ts(tx.now)),
        body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
            marker_id,
            label,
        })),
        attachments: Vec::new(),
        citations: Vec::new(),
    });
}
