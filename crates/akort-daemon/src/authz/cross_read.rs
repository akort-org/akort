// SPDX-License-Identifier: AGPL-3.0-only
//! Actor-scoped cross-mission transcript read authorization backed by `thread_read_grants`.

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use akort_proto::v1::transcript_item::Body;
use akort_proto::v1::transcript_read_bounds::Start;
use akort_proto::{MAX_TRANSCRIPT_READ_ITEMS, MAX_TRANSCRIPT_READ_TOKENS};
use std::ops::Range;

use serde_json::{Map, Value, json};
use tonic::Status;

use super::{
    ActorKind, BuiltInTool, ReadScope, Viewer, agent_can_see_thread, authorize_read,
    canonical_agent_mission, canonical_thread_agent, effective_role_class, role_allowlist,
    verify_actor_active_in_tx,
};
use crate::DaemonError;
use crate::daemon::{Actor, AkortDaemon};
use crate::error::{Rejection, invalid, issue, not_found, unsupported};
use crate::harness::pool::{bearer_spans, is_bearer_char, redact_bearers};
use crate::mcp::preamble::estimate_tokens;
use crate::state::DaemonState;
use crate::storage::{
    Accepted, Decision, ThreadReadGrant, Tx, active_thread_read_grant, insert_thread_read_grant,
    revoke_thread_read_grant as revoke_grant_row,
};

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
    let viewer = Viewer::new(
        actor,
        effective_role_class(conn, role_key),
        role_allowlist(conn, role_key),
    );
    // Re-read in this snapshot: an `UpdateRole` that lands after MCP admission must still deny.
    if !viewer.has(BuiltInTool::SubtreeRead) {
        return Err(denied());
    }
    let target_mission = canonical_agent_mission(state, owner).ok_or_else(denied)?;
    if target_mission == mission_id {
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
    let start = match bounds.start {
        Some(Start::AfterOrdinal(after)) => thread.partition_point(|i| i.ordinal <= after),
        Some(Start::Tail(tail)) => thread.len().saturating_sub(tail as usize),
        None => 0,
    };
    let max_items = bounds.max_items.unwrap_or(MAX_TRANSCRIPT_READ_ITEMS) as usize;
    let max_tokens = bounds.max_tokens.unwrap_or(MAX_TRANSCRIPT_READ_TOKENS) as usize;
    let end = thread.len().min(start.saturating_add(max_items));
    let texts = redacted_texts(&thread, start..end);
    let mut items: Vec<Value> = Vec::new();
    for (item, text) in thread[start..end].iter().zip(texts) {
        let mut rendered = render_item(item, text);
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
    let more = last.is_some_and(|last| thread[start..].iter().any(|item| item.ordinal > last));
    json!({
        "thread_id": thread_id,
        "items": items,
        "next_after_ordinal": last.filter(|_| more),
    })
}

/// The redacted text of each row in `page`, masking bearers that span row or page boundaries.
fn redacted_texts(thread: &[&v1::TranscriptItem], page: Range<usize>) -> Vec<String> {
    let splits = |row: &&v1::TranscriptItem| body_text(row).contains(|c| !is_bearer_char(c));
    let mut first = page.start;
    while first > 0 {
        first -= 1;
        if splits(&thread[first]) {
            break;
        }
    }
    let mut last = page.end;
    while last < thread.len() {
        last += 1;
        if splits(&thread[last - 1]) {
            break;
        }
    }
    let mut stream = String::new();
    let mut rows = Vec::with_capacity(last - first);
    for row in &thread[first..last] {
        let at = stream.len();
        stream.push_str(body_text(row));
        rows.push(at..stream.len());
    }
    let spans: Vec<Range<usize>> = bearer_spans(&stream).collect();
    rows[page.start - first..page.end - first]
        .iter()
        .map(|row| {
            let mut out = String::with_capacity(row.len());
            let mut copied = row.start;
            for span in spans
                .iter()
                .filter(|span| span.start < row.end && span.end > row.start)
            {
                out.push_str(&stream[copied..span.start.max(row.start)]);
                out.push_str("[redacted]");
                copied = span.end.min(row.end);
            }
            out.push_str(&stream[copied..row.end]);
            out
        })
        .collect()
}

/// The free-text body of a row: the part long outputs are chunked across.
fn body_text(item: &v1::TranscriptItem) -> &str {
    match &item.body {
        Some(Body::Text(text)) => &text.text,
        Some(Body::Tool(tool)) => &tool.summary,
        Some(Body::Spawn(spawn)) => &spawn.title,
        Some(Body::Approval(approval)) => &approval.summary,
        Some(Body::Marker(marker)) => &marker.label,
        Some(Body::Evidence(_) | Body::Handoff(_)) | None => "",
    }
}

fn page_tokens(items: &[Value]) -> usize {
    estimate_tokens(&Value::from(items.to_vec()).to_string())
}

/// Cuts a lone oversized item, text first and then its ids, so every page fits its budget and the cursor advances.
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
    if page_tokens(std::slice::from_ref(item)) <= max_tokens {
        return;
    }
    if let Value::Object(fields) = item {
        for (key, value) in fields.iter_mut() {
            if key != "kind" && value.is_string() {
                *value = Value::from("");
            }
        }
    }
}

fn render_item(item: &v1::TranscriptItem, text: String) -> Value {
    let mut out = Map::new();
    out.insert("ordinal".into(), item.ordinal.into());
    out.insert(
        "turn_id".into(),
        redact_bearers(&item.turn_id).into_owned().into(),
    );
    let mut field = |key: &str, value: &str| {
        out.insert(key.into(), redact_bearers(value).into_owned().into());
    };
    let kind = match &item.body {
        Some(Body::Text(text)) => {
            field("author_id", &text.author_id);
            "text"
        }
        Some(Body::Tool(tool)) => {
            field("tool_key", &tool.tool_key);
            "tool"
        }
        Some(Body::Spawn(spawn)) => {
            field("child_agent_id", &spawn.child_agent_id);
            field("role_key", &spawn.role_key);
            "spawn"
        }
        Some(Body::Approval(approval)) => {
            field("request_id", &approval.request_id);
            "approval"
        }
        Some(Body::Marker(marker)) => {
            field("marker_id", &marker.marker_id);
            "marker"
        }
        Some(Body::Evidence(evidence)) => {
            field("ref_id", &evidence.id);
            "evidence"
        }
        Some(Body::Handoff(handoff)) => {
            field("from_account_key", &handoff.from_account_key);
            field("to_account_key", &handoff.to_account_key);
            "handoff"
        }
        None => "empty",
    };
    out.insert("kind".into(), kind.into());
    if !matches!(item.body, Some(Body::Evidence(_) | Body::Handoff(_)) | None) {
        out.insert("text".into(), text.into());
    }
    Value::Object(out)
}

/// The smallest `max_tokens` a transcript page accepts: room for any fully shrunk item, so every page fits its budget.
pub const MIN_TRANSCRIPT_READ_TOKENS: u32 = 128;

const GRANT_REF_KIND: &str = "thread_read_grants";

/// Owner-only: binds an active grant to the canonical thread and mission, keyed by the request so a replay returns it.
pub fn create_thread_read_grant(
    tx: &mut Tx,
    request: &v1::CreateThreadReadGrantRequest,
) -> Decision {
    let client_request_id = request
        .meta
        .as_ref()
        .map(|meta| meta.client_request_id.as_str())
        .filter(|id| !id.is_empty())
        .ok_or_else(invalid)?;
    let grantee_kind = match request
        .grantee_kind
        .map(v1::ThreadReadGranteeKind::try_from)
    {
        Some(Ok(v1::ThreadReadGranteeKind::Agent)) => "agent",
        Some(Ok(v1::ThreadReadGranteeKind::Principal)) => "principal",
        _ => return Err(invalid()),
    };
    if request.grantee_id.is_empty() {
        return Err(invalid());
    }
    if grantee_kind == "agent" && tx.get::<v1::Agent>(&request.grantee_id).is_none() {
        return Err(not_found());
    }
    let state = tx.state();
    let target_mission_id = canonical_thread_agent(state, &request.thread_id)
        .and_then(|owner| canonical_agent_mission(state, owner))
        .ok_or_else(not_found)?
        .to_owned();
    let grant_id = format!(
        "trg-{}",
        crate::staging::digest(format!("{}\0{client_request_id}", tx.actor).as_bytes())
    );
    let grant = ThreadReadGrant {
        grant_id,
        grantor_principal: tx.actor.to_owned(),
        grantee_kind: grantee_kind.to_owned(),
        grantee_id: request.grantee_id.clone(),
        target_thread_id: request.thread_id.clone(),
        target_mission_id,
        created_at_ms: tx.now.timestamp_millis(),
    };
    if let Some(existing) = thread_read_grant(tx.sql, &grant.grant_id).map_err(sql_failed)? {
        let same = existing.grant.grantee_kind == grant.grantee_kind
            && existing.grant.grantee_id == grant.grantee_id
            && existing.grant.target_thread_id == grant.target_thread_id;
        return match same {
            true => Ok(grant_accepted(
                tx,
                &existing.grant.grant_id,
                existing.revoked,
            )),
            false => Err(issue(IssueCode::IdempotencyConflict)),
        };
    }
    let active = active_thread_read_grant(
        tx.sql,
        grantee_kind,
        &grant.grantee_id,
        &grant.target_thread_id,
    )
    .map_err(sql_failed)?;
    if let Some(active) = active {
        return Ok(grant_accepted(tx, &active.grant_id, false));
    }
    insert_thread_read_grant(tx.sql, &grant).map_err(sql_failed)?;
    Ok(grant_accepted(tx, &grant.grant_id, false))
}

/// Owner-only and final; revoking an already revoked grant succeeds without changing it.
pub fn revoke_thread_read_grant(
    tx: &mut Tx,
    request: &v1::RevokeThreadReadGrantRequest,
) -> Decision {
    let existing = thread_read_grant(tx.sql, &request.grant_id)
        .map_err(sql_failed)?
        .ok_or_else(not_found)?;
    if !existing.revoked {
        let now_ms = tx.now.timestamp_millis();
        revoke_grant_row(tx.sql, &request.grant_id, tx.actor, now_ms).map_err(sql_failed)?;
    }
    Ok(grant_accepted(tx, &request.grant_id, true))
}

struct StoredGrant {
    grant: ThreadReadGrant,
    revoked: bool,
}

fn sql_failed(_: DaemonError) -> Rejection {
    unsupported()
}

fn thread_read_grant(
    conn: &rusqlite::Connection,
    grant_id: &str,
) -> Result<Option<StoredGrant>, DaemonError> {
    use rusqlite::OptionalExtension;
    Ok(conn.query_row(
        "SELECT grantor_principal, grantee_kind, grantee_id, target_thread_id, target_mission_id,
                created_at_ms, revoked_at_ms IS NOT NULL
         FROM thread_read_grants WHERE grant_id = ?1",
        [grant_id],
        |row| {
            Ok(StoredGrant {
                grant: ThreadReadGrant {
                    grant_id: grant_id.to_owned(),
                    grantor_principal: row.get(0)?,
                    grantee_kind: row.get(1)?,
                    grantee_id: row.get(2)?,
                    target_thread_id: row.get(3)?,
                    target_mission_id: row.get(4)?,
                    created_at_ms: row.get(5)?,
                },
                revoked: row.get(6)?,
            })
        },
    )
    .optional()?)
}

/// The grant's ref: revision 1 while active, 2 once revoked.
fn grant_accepted(tx: &Tx, grant_id: &str, revoked: bool) -> Accepted {
    let revision = if revoked { 2 } else { 1 };
    Accepted::completed(
        revision,
        Some(tx.make_ref(GRANT_REF_KIND, grant_id, revision)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_transcript_min_budget_fits_every_fully_shrunk_kind() {
        let long = "x".repeat(4_096);
        let bodies = [
            Body::Text(v1::TextSegment {
                author_id: long.clone(),
                text: long.clone(),
                ..Default::default()
            }),
            Body::Tool(v1::ToolSummary {
                tool_key: long.clone(),
                summary: long.clone(),
                ..Default::default()
            }),
            Body::Spawn(v1::SpawnNotice {
                child_agent_id: long.clone(),
                role_key: long.clone(),
                title: long.clone(),
            }),
            Body::Approval(v1::ApprovalNotice {
                request_id: long.clone(),
                summary: long.clone(),
            }),
            Body::Marker(v1::MarkerNotice {
                marker_id: long.clone(),
                label: long.clone(),
            }),
            Body::Evidence(v1::Ref {
                id: long.clone(),
                ..Default::default()
            }),
            Body::Handoff(v1::HandoffNotice {
                from_account_key: long.clone(),
                to_account_key: long.clone(),
                ..Default::default()
            }),
        ];
        let budget = MIN_TRANSCRIPT_READ_TOKENS as usize;
        for body in bodies {
            let item = v1::TranscriptItem {
                ordinal: u64::MAX,
                turn_id: long.clone(),
                body: Some(body),
                ..Default::default()
            };
            let mut rendered = render_item(&item, body_text(&item).to_owned());
            shrink_to_budget(&mut rendered, budget);
            assert!(
                page_tokens(std::slice::from_ref(&rendered)) <= budget,
                "{rendered}"
            );
        }
    }

    #[test]
    fn read_transcript_masks_a_bearer_split_across_rows() {
        let rows = ["a akort-ag", "ent:tok:0123", "4567 b"];
        let items: Vec<v1::TranscriptItem> = rows
            .iter()
            .map(|text| v1::TranscriptItem {
                body: Some(Body::Text(v1::TextSegment {
                    text: (*text).to_owned(),
                    ..Default::default()
                })),
                ..Default::default()
            })
            .collect();
        let thread: Vec<&v1::TranscriptItem> = items.iter().collect();
        assert_eq!(
            redacted_texts(&thread, 0..3),
            ["a [redacted]", "[redacted]", "[redacted] b"]
        );
        assert_eq!(redacted_texts(&thread, 1..2), ["[redacted]"]);
        assert_eq!(redacted_texts(&thread, 2..3), ["[redacted] b"]);
    }
}
