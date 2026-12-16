// SPDX-License-Identifier: AGPL-3.0-only
//! Actor-scoped cross-mission transcript read authorization backed by `thread_read_grants`.

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use akort_proto::v1::transcript_read_bounds::Start;
use akort_proto::{MAX_TRANSCRIPT_READ_ITEMS, MAX_TRANSCRIPT_READ_TOKENS};
use serde_json::{Map, Value, json};
use tonic::Status;

use super::{
    ActorKind, ReadScope, Viewer, agent_can_see_thread, authorize_read, canonical_agent_mission,
    canonical_thread_agent, effective_role_class, role_allowlist, verify_actor_active_in_tx,
};
use crate::daemon::{Actor, AkortDaemon};
use crate::harness::pool::redact_bearers;
use crate::mcp::preamble::estimate_tokens;
use crate::state::DaemonState;
use crate::storage::active_thread_read_grant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptTarget {
    Agent(String),
    Thread(String),
}

/// The one refusal for unknown and unauthorized targets alike, so a denial never reveals existence.
fn denied() -> Status {
    Status::permission_denied("transcript is not readable by this caller")
}

/// Authorizes and reads one page in a single snapshot: the projection read lock blocks every
/// writer commit, and one SQLite read transaction covers the token, role and grant rows.
pub async fn read_transcript(
    daemon: &AkortDaemon,
    actor: &Actor,
    target: TranscriptTarget,
    bounds: v1::TranscriptReadBounds,
) -> Result<Value, Status> {
    let state = daemon.store.state.clone();
    let actor = actor.clone();
    daemon
        .store
        .read_sql(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let state = state.read();
            let page = authorize_cross_mission_read(&tx, &state, &actor, &target)
                .map(|thread_id| transcript_page(&state, &thread_id, &bounds));
            tx.rollback()?;
            Ok(page)
        })
        .await?
}

/// Resolves `target` to its canonical thread id if `actor` may read it.
pub fn authorize_cross_mission_read(
    conn: &rusqlite::Connection,
    state: &DaemonState,
    actor: &Actor,
    target: &TranscriptTarget,
) -> Result<String, Status> {
    verify_actor_active_in_tx(conn, state, actor).map_err(|_| denied())?;
    let (thread_id, owner) = match target {
        TranscriptTarget::Agent(agent_id) => state
            .get::<v1::Agent>(agent_id)
            .filter(|agent| !agent.thread_id.is_empty())
            .map(|agent| (agent.thread_id.clone(), agent_id.as_str())),
        TranscriptTarget::Thread(thread_id) => {
            canonical_thread_agent(state, thread_id).map(|owner| (thread_id.clone(), owner))
        }
    }
    .ok_or_else(denied)?;
    let ActorKind::Agent {
        agent_id,
        role_key,
        mission_id,
        ..
    } = &actor.kind
    else {
        return Ok(thread_id);
    };
    let target_mission = canonical_agent_mission(state, owner).ok_or_else(denied)?;
    if target_mission == mission_id {
        let viewer = Viewer::new(
            actor,
            effective_role_class(conn, role_key),
            role_allowlist(conn, role_key),
        );
        let scope = ReadScope::Thread {
            thread_id: Some(thread_id.clone()),
        };
        let visible = authorize_read(state, &viewer, &scope).is_ok()
            && agent_can_see_thread(state, &viewer, &thread_id);
        return visible.then_some(thread_id).ok_or_else(denied);
    }
    for (kind, grantee) in [("agent", agent_id), ("principal", &actor.principal)] {
        let grant = active_thread_read_grant(conn, kind, grantee, &thread_id)?;
        if grant.is_some_and(|grant| grant.target_mission_id == target_mission) {
            return Ok(thread_id);
        }
    }
    Err(denied())
}

fn transcript_page(
    state: &DaemonState,
    thread_id: &str,
    bounds: &v1::TranscriptReadBounds,
) -> Value {
    let mut thread: Vec<&v1::TranscriptItem> = state
        .rows::<v1::TranscriptItem>()
        .values()
        .filter(|item| item.thread_id == thread_id)
        .collect();
    thread.sort_by_key(|item| item.ordinal);
    let window = match bounds.start {
        Some(Start::AfterOrdinal(after)) => {
            &thread[thread.partition_point(|i| i.ordinal <= after)..]
        }
        Some(Start::Tail(tail)) => &thread[thread.len().saturating_sub(tail as usize)..],
        None => &thread[..],
    };
    let max_items = bounds.max_items.unwrap_or(MAX_TRANSCRIPT_READ_ITEMS) as usize;
    let max_tokens = bounds.max_tokens.unwrap_or(MAX_TRANSCRIPT_READ_TOKENS) as usize;
    let mut items: Vec<Value> = Vec::new();
    for item in window.iter().take(max_items) {
        let mut rendered = render_item(item);
        items.push(rendered.clone());
        if page_tokens(&items) <= max_tokens {
            continue;
        }
        items.pop();
        if !items.is_empty() {
            break;
        }
        shrink_to_budget(&mut rendered, max_tokens);
        items.push(rendered);
        break;
    }
    let last = items.last().and_then(|item| item["ordinal"].as_u64());
    let more = last.is_some_and(|last| window.iter().any(|item| item.ordinal > last));
    json!({
        "thread_id": thread_id,
        "items": items,
        "next_after_ordinal": last.filter(|_| more),
    })
}

fn page_tokens(items: &[Value]) -> usize {
    estimate_tokens(&Value::from(items.to_vec()).to_string())
}

/// Cuts the text of a lone oversized item so every page fits its budget and the cursor advances.
fn shrink_to_budget(item: &mut Value, max_tokens: usize) {
    item["truncated"] = Value::Bool(true);
    let text = item
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut keep = text.len();
    while page_tokens(std::slice::from_ref(item)) > max_tokens && keep > 0 {
        keep /= 2;
        while !text.is_char_boundary(keep) {
            keep -= 1;
        }
        item["text"] = Value::from(&text[..keep]);
    }
}

fn render_item(item: &v1::TranscriptItem) -> Value {
    let mut out = Map::new();
    out.insert("ordinal".into(), item.ordinal.into());
    out.insert("turn_id".into(), item.turn_id.clone().into());
    let mut field = |key: &str, value: &str| {
        out.insert(key.into(), redact_bearers(value).into_owned().into());
    };
    match &item.body {
        Some(Body::Text(text)) => {
            field("kind", "text");
            field("author_id", &text.author_id);
            field("text", &text.text);
        }
        Some(Body::Tool(tool)) => {
            field("kind", "tool");
            field("tool_key", &tool.tool_key);
            field("text", &tool.summary);
        }
        Some(Body::Spawn(spawn)) => {
            field("kind", "spawn");
            field("child_agent_id", &spawn.child_agent_id);
            field("role_key", &spawn.role_key);
            field("text", &spawn.title);
        }
        Some(Body::Approval(approval)) => {
            field("kind", "approval");
            field("request_id", &approval.request_id);
            field("text", &approval.summary);
        }
        Some(Body::Marker(marker)) => {
            field("kind", "marker");
            field("marker_id", &marker.marker_id);
            field("text", &marker.label);
        }
        Some(Body::Evidence(evidence)) => {
            field("kind", "evidence");
            field("ref_id", &evidence.id);
        }
        Some(Body::Handoff(handoff)) => {
            field("kind", "handoff");
            field("from_account_key", &handoff.from_account_key);
            field("to_account_key", &handoff.to_account_key);
        }
        None => field("kind", "empty"),
    }
    Value::Object(out)
}
