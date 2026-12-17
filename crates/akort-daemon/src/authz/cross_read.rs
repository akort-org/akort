// SPDX-License-Identifier: AGPL-3.0-only
//! Actor-scoped cross-mission transcript read authorization backed by `thread_read_grants`.

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use akort_proto::v1::transcript_item::Body;
use akort_proto::v1::transcript_read_bounds::Start;
use akort_proto::{MAX_TRANSCRIPT_READ_ITEMS, MAX_TRANSCRIPT_READ_TOKENS};
use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::ops::Range;

use serde::Serialize;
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
use crate::paging::ReadCut;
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

/// Validates `TranscriptReadBounds` for both MCP `read_transcript` and direct service callers.
pub fn validate_transcript_bounds(bounds: &v1::TranscriptReadBounds) -> Result<(), String> {
    akort_proto::validate_transcript_read(bounds).map_err(|error| error.to_string())?;
    if bounds
        .max_tokens
        .is_some_and(|max| max < MIN_TRANSCRIPT_READ_TOKENS)
    {
        return Err(format!(
            "max_tokens must be at least {MIN_TRANSCRIPT_READ_TOKENS}"
        ));
    }
    Ok(())
}

/// Authorizes and reads one bounded page in a single snapshot: the projection read lock and SQLite
/// read transaction cover only authorization and bounded window selection; redaction, JSON
/// rendering, token budgeting, and truncation run after both are released.
///
/// `bounds.max_tokens` (from [`MIN_TRANSCRIPT_READ_TOKENS`] up to `MAX_TRANSCRIPT_READ_TOKENS`)
/// budgets the entire serialized JSON response (`estimate_tokens`), including:
/// - Top-level envelope fields: `items`, `next_after_ordinal`, `thread_id`.
/// - Per-item fields: `ordinal`, `turn_id`, `kind`, optional `text` (`text`, `tool`, `spawn`,
///   `approval`, `marker`), optional `truncated: true`, and kind-specific string metadata
///   (`author_id`, `tool_key`, `child_agent_id`, `role_key`, `request_id`, `marker_id`, `ref_id`,
///   `from_account_key`, `to_account_key`).
///
/// Unrendered proto fields (`ref`, `wave_id`, `occurred_at`, `attachments`, `continuation_ref`,
/// `author_role`, `author_label`) are omitted from the payload and do not count toward `max_tokens`.
pub async fn read_transcript(
    daemon: &AkortDaemon,
    actor: &Actor,
    target: TranscriptTarget,
    bounds: v1::TranscriptReadBounds,
) -> Result<Value, Status> {
    validate_transcript_bounds(&bounds).map_err(Status::invalid_argument)?;
    let state = daemon.store.state.clone();
    let actor = actor.clone();
    let snapshot = daemon
        .store
        .read_sql(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let state = state.read();
            let selected = authorize_cross_mission_read(&tx, &state, &actor, &target)
                .map(|thread_id| select_transcript_window(&state, &thread_id, &bounds));
            drop(state);
            tx.rollback()?;
            Ok(selected)
        })
        .await??;
    render_transcript_window(&snapshot, &bounds)
}

/// Resolves `target` to its canonical thread id if `actor` may read it.
///
/// For agent callers, capability lookup precedes target resolution, thread lookup scans all agents
/// without short-circuiting, and unknown-target denials run the same visibility and SQLite grant
/// queries as unauthorized existing targets so denials cannot leak existence through timing.
pub fn authorize_cross_mission_read(
    conn: &rusqlite::Connection,
    state: &DaemonState,
    actor: &Actor,
    target: &TranscriptTarget,
) -> Result<String, Status> {
    verify_actor_active_in_tx(conn, state, actor).map_err(|_| denied())?;
    let resolve_target = || -> Option<(String, &str)> {
        match target {
            TranscriptTarget::Agent(agent_id) => state
                .get::<v1::Agent>(agent_id)
                .filter(|agent| !agent.thread_id.is_empty())
                .map(|agent| (agent.thread_id.clone(), agent_id.as_str())),
            TranscriptTarget::Thread(thread_id) => {
                // Full scan without early return so table position cannot leak existence.
                let mut owner = None;
                for (id, agent) in &state.tables.agents {
                    if owner.is_none() && agent.thread_id == *thread_id {
                        owner = Some(id.as_str());
                    }
                }
                owner.map(|owner| (thread_id.clone(), owner))
            }
        }
    };
    let ActorKind::Agent {
        agent_id,
        role_key,
        mission_id,
        ..
    } = &actor.kind
    else {
        let (thread_id, _) = resolve_target().ok_or_else(denied)?;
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
    let resolved = resolve_target().and_then(|(thread_id, owner)| {
        canonical_agent_mission(state, owner).map(|target_mission| (thread_id, target_mission))
    });
    let probe_thread = resolved.as_ref().map_or_else(
        || match target {
            TranscriptTarget::Agent(id) | TranscriptTarget::Thread(id) => id.as_str(),
        },
        |(thread_id, _)| thread_id.as_str(),
    );
    let scope = ReadScope::Thread {
        thread_id: Some(probe_thread.to_owned()),
    };
    let read_ok = authorize_read(state, &viewer, &scope).is_ok();
    let thread_ok = agent_can_see_thread(state, &viewer, probe_thread);
    let same_mission_visible = read_ok && thread_ok;
    // Always run both SQL grant lookups so unknown, same-mission, and cross-mission denials
    // execute identical SQL work.
    let agent_grant = active_thread_read_grant(conn, "agent", agent_id, probe_thread)?;
    let principal_grant =
        active_thread_read_grant(conn, "principal", &actor.principal, probe_thread)?;
    let Some((thread_id, target_mission)) = resolved else {
        return Err(denied());
    };
    if target_mission == mission_id {
        return same_mission_visible.then_some(thread_id).ok_or_else(denied);
    }
    let granted = [agent_grant, principal_grant]
        .into_iter()
        .flatten()
        .any(|grant| grant.target_mission_id == target_mission);
    granted.then_some(thread_id).ok_or_else(denied)
}

#[derive(Clone, Copy)]
struct Keyed<'a> {
    key: (u64, usize),
    item: &'a v1::TranscriptItem,
}

impl PartialEq for Keyed<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for Keyed<'_> {}

impl PartialOrd for Keyed<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Keyed<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

#[derive(Debug, Clone)]
enum SnapshotBody {
    Text {
        author_id: String,
        author_role: Option<i32>,
        text: String,
    },
    Tool {
        tool_key: String,
        summary: String,
    },
    Spawn {
        child_agent_id: String,
        role_key: String,
        title: String,
    },
    Approval {
        request_id: String,
        summary: String,
    },
    Marker {
        marker_id: String,
        label: String,
    },
    Evidence {
        ref_id: String,
    },
    Handoff {
        from_account_key: String,
        to_account_key: String,
    },
    Empty,
}

#[derive(Debug, Clone)]
struct SnapshotRow {
    ordinal: u64,
    turn_id: String,
    body: SnapshotBody,
}

impl SnapshotRow {
    fn from_item(item: &v1::TranscriptItem) -> Self {
        let body = match &item.body {
            Some(Body::Text(text)) => SnapshotBody::Text {
                author_id: text.author_id.clone(),
                author_role: text.author_role,
                text: text.text.clone(),
            },
            Some(Body::Tool(tool)) => SnapshotBody::Tool {
                tool_key: tool.tool_key.clone(),
                summary: tool.summary.clone(),
            },
            Some(Body::Spawn(spawn)) => SnapshotBody::Spawn {
                child_agent_id: spawn.child_agent_id.clone(),
                role_key: spawn.role_key.clone(),
                title: spawn.title.clone(),
            },
            Some(Body::Approval(approval)) => SnapshotBody::Approval {
                request_id: approval.request_id.clone(),
                summary: approval.summary.clone(),
            },
            Some(Body::Marker(marker)) => SnapshotBody::Marker {
                marker_id: marker.marker_id.clone(),
                label: marker.label.clone(),
            },
            Some(Body::Evidence(evidence)) => SnapshotBody::Evidence {
                ref_id: evidence.id.clone(),
            },
            Some(Body::Handoff(handoff)) => SnapshotBody::Handoff {
                from_account_key: handoff.from_account_key.clone(),
                to_account_key: handoff.to_account_key.clone(),
            },
            None => SnapshotBody::Empty,
        };
        Self {
            ordinal: item.ordinal,
            turn_id: item.turn_id.clone(),
            body,
        }
    }

    fn body_text(&self) -> &str {
        match &self.body {
            SnapshotBody::Text { text, .. } => text,
            SnapshotBody::Tool { summary, .. } => summary,
            SnapshotBody::Spawn { title, .. } => title,
            SnapshotBody::Approval { summary, .. } => summary,
            SnapshotBody::Marker { label, .. } => label,
            SnapshotBody::Evidence { .. } | SnapshotBody::Handoff { .. } | SnapshotBody::Empty => {
                ""
            }
        }
    }

    fn text_stream_key(&self) -> Option<(&str, &str, Option<i32>)> {
        match &self.body {
            SnapshotBody::Text {
                author_id,
                author_role,
                ..
            } => Some((self.turn_id.as_str(), author_id.as_str(), *author_role)),
            _ => None,
        }
    }
}

struct TranscriptWindow {
    thread_id: String,
    before_text: String,
    rows: Vec<SnapshotRow>,
    after_text: String,
    newest: Option<u64>,
}

/// Only consecutive `Body::Text` rows from the same turn and speaker form one chunked text stream.
fn text_stream_key(item: &v1::TranscriptItem) -> Option<(&str, &str, Option<i32>)> {
    match &item.body {
        Some(Body::Text(text)) => Some((
            item.turn_id.as_str(),
            text.author_id.as_str(),
            text.author_role,
        )),
        _ => None,
    }
}

fn same_text_stream(a: &v1::TranscriptItem, b: &v1::TranscriptItem) -> bool {
    matches!(
        (text_stream_key(a), text_stream_key(b)),
        (Some(ka), Some(kb)) if ka == kb
    )
}

fn same_snapshot_stream(a: &SnapshotRow, b: &SnapshotRow) -> bool {
    matches!(
        (a.text_stream_key(), b.text_stream_key()),
        (Some(ka), Some(kb)) if ka == kb
    )
}

fn edge_needs_before(page: &[Keyed<'_>]) -> bool {
    let Some(first) = page.first() else {
        return false;
    };
    if text_stream_key(first.item).is_none() {
        return false;
    }
    for row in page {
        if !same_text_stream(first.item, row.item) {
            return false;
        }
        let text = body_text(row.item);
        if text.is_empty() {
            continue;
        }
        return text.chars().next().is_some_and(is_bearer_char);
    }
    false
}

fn edge_needs_after(page: &[Keyed<'_>]) -> bool {
    let Some(last) = page.last() else {
        return false;
    };
    if text_stream_key(last.item).is_none() {
        return false;
    }
    for row in page.iter().rev() {
        if !same_text_stream(last.item, row.item) {
            return false;
        }
        let text = body_text(row.item);
        if text.is_empty() {
            continue;
        }
        return text.chars().next_back().is_some_and(is_bearer_char);
    }
    false
}

fn push_smallest<'a>(heap: &mut BinaryHeap<Keyed<'a>>, cap: usize, entry: Keyed<'a>) -> bool {
    if cap == 0 {
        return true;
    }
    if heap.len() < cap {
        heap.push(entry);
        false
    } else if let Some(top) = heap.peek()
        && entry.key < top.key
    {
        heap.pop();
        heap.push(entry);
        true
    } else {
        true
    }
}

fn push_largest<'a>(
    heap: &mut BinaryHeap<Reverse<Keyed<'a>>>,
    cap: usize,
    entry: Keyed<'a>,
) -> bool {
    if cap == 0 {
        return true;
    }
    if heap.len() < cap {
        heap.push(Reverse(entry));
        false
    } else if let Some(Reverse(top)) = heap.peek()
        && entry.key > top.key
    {
        heap.pop();
        heap.push(Reverse(entry));
        true
    } else {
        true
    }
}

fn collect_before_lookaround(rows: &[&v1::TranscriptItem], anchor: &v1::TranscriptItem) -> String {
    if text_stream_key(anchor).is_none() {
        return String::new();
    }
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut pieces = Vec::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    for row in rows.iter().rev() {
        if !same_text_stream(row, anchor) {
            break;
        }
        let text = body_text(row);
        if text.is_empty() {
            continue;
        }
        let taken = &text[text.ceil_char_boundary(text.len().saturating_sub(need))..];
        if taken.is_empty() {
            break;
        }
        pieces.push(taken);
        need -= taken.len();
        if need == 0 || delimited(taken) || taken.len() < text.len() {
            break;
        }
    }
    pieces.iter().rev().copied().collect()
}

fn collect_after_lookaround(rows: &[&v1::TranscriptItem], anchor: &v1::TranscriptItem) -> String {
    if text_stream_key(anchor).is_none() {
        return String::new();
    }
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut pieces = Vec::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    for row in rows {
        if !same_text_stream(anchor, row) {
            break;
        }
        let text = body_text(row);
        if text.is_empty() {
            continue;
        }
        let taken = &text[..text.floor_char_boundary(need)];
        if taken.is_empty() {
            break;
        }
        pieces.push(taken);
        need -= taken.len();
        if need == 0 || delimited(taken) || taken.len() < text.len() {
            break;
        }
    }
    pieces.into_iter().collect()
}

/// Selects at most `max_items` page rows and bounded edge lookaround under the read lock, keeping
/// memory and sorting `O(max_items + MAX_AGENT_BEARER_LEN)` regardless of thread length.
fn select_transcript_window(
    state: &DaemonState,
    thread_id: &str,
    bounds: &v1::TranscriptReadBounds,
) -> TranscriptWindow {
    let max_items = bounds.max_items.unwrap_or(MAX_TRANSCRIPT_READ_ITEMS) as usize;
    let mut newest: Option<u64> = None;
    let mut has_before = false;
    let mut has_after = false;
    let mut page: Vec<Keyed<'_>>;
    let mut tail_after: Option<Vec<&v1::TranscriptItem>> = None;

    match bounds.start {
        Some(Start::Tail(tail)) => {
            let tail_len = tail as usize;
            let mut heap: BinaryHeap<Reverse<Keyed<'_>>> = BinaryHeap::with_capacity(tail_len);
            let mut total = 0usize;
            for (idx, item) in state.rows::<v1::TranscriptItem>().values().enumerate() {
                if item.thread_id != thread_id {
                    continue;
                }
                total += 1;
                newest = Some(newest.map_or(item.ordinal, |n| n.max(item.ordinal)));
                push_largest(
                    &mut heap,
                    tail_len,
                    Keyed {
                        key: (item.ordinal, idx),
                        item,
                    },
                );
            }
            has_before = total > tail_len;
            let mut tail_items: Vec<Keyed<'_>> = heap.into_iter().map(|Reverse(k)| k).collect();
            tail_items.sort_unstable_by_key(|k| k.key);
            if tail_items.len() > max_items {
                let extra = tail_items.split_off(max_items);
                tail_after = Some(extra.into_iter().map(|k| k.item).collect());
            } else {
                tail_after = Some(Vec::new());
            }
            page = tail_items;
        }
        Some(Start::AfterOrdinal(after)) => {
            let mut heap: BinaryHeap<Keyed<'_>> = BinaryHeap::with_capacity(max_items);
            for (idx, item) in state.rows::<v1::TranscriptItem>().values().enumerate() {
                if item.thread_id != thread_id {
                    continue;
                }
                newest = Some(newest.map_or(item.ordinal, |n| n.max(item.ordinal)));
                if item.ordinal <= after {
                    has_before = true;
                    continue;
                }
                if push_smallest(
                    &mut heap,
                    max_items,
                    Keyed {
                        key: (item.ordinal, idx),
                        item,
                    },
                ) {
                    has_after = true;
                }
            }
            page = heap.into_vec();
            page.sort_unstable_by_key(|k| k.key);
        }
        None => {
            let mut heap: BinaryHeap<Keyed<'_>> = BinaryHeap::with_capacity(max_items);
            for (idx, item) in state.rows::<v1::TranscriptItem>().values().enumerate() {
                if item.thread_id != thread_id {
                    continue;
                }
                newest = Some(newest.map_or(item.ordinal, |n| n.max(item.ordinal)));
                if push_smallest(
                    &mut heap,
                    max_items,
                    Keyed {
                        key: (item.ordinal, idx),
                        item,
                    },
                ) {
                    has_after = true;
                }
            }
            page = heap.into_vec();
            page.sort_unstable_by_key(|k| k.key);
        }
    }

    if page.is_empty() {
        return TranscriptWindow {
            thread_id: thread_id.to_owned(),
            before_text: String::new(),
            rows: Vec::new(),
            after_text: String::new(),
            newest,
        };
    }

    let first = page[0];
    let last = *page.last().expect("non-empty page");
    let need_before = has_before && edge_needs_before(&page);
    let mut after_text = match &tail_after {
        Some(extra) => collect_after_lookaround(extra, last.item),
        None => String::new(),
    };
    let need_after_scan = tail_after.is_none() && has_after && edge_needs_after(&page);
    let mut before_text = String::new();

    if need_before || need_after_scan {
        let mut barrier_before: Option<(u64, usize)> = None;
        let mut before_heap: BinaryHeap<Reverse<Keyed<'_>>> = BinaryHeap::new();
        let mut barrier_after: Option<(u64, usize)> = None;
        let mut after_heap: BinaryHeap<Keyed<'_>> = BinaryHeap::new();

        for (idx, item) in state.rows::<v1::TranscriptItem>().values().enumerate() {
            if item.thread_id != thread_id {
                continue;
            }
            let key = (item.ordinal, idx);
            if need_before && key < first.key {
                if !same_text_stream(item, first.item) {
                    barrier_before = Some(barrier_before.map_or(key, |b| b.max(key)));
                } else if !body_text(item).is_empty() {
                    push_largest(&mut before_heap, MAX_AGENT_BEARER_LEN, Keyed { key, item });
                }
            } else if need_after_scan && key > last.key {
                if !same_text_stream(last.item, item) {
                    barrier_after = Some(barrier_after.map_or(key, |b| b.min(key)));
                } else if !body_text(item).is_empty() {
                    push_smallest(&mut after_heap, MAX_AGENT_BEARER_LEN, Keyed { key, item });
                }
            }
        }

        if need_before {
            let mut before_items: Vec<Keyed<'_>> = before_heap
                .into_iter()
                .map(|Reverse(k)| k)
                .filter(|k| barrier_before.is_none_or(|barrier| k.key > barrier))
                .collect();
            before_items.sort_unstable_by_key(|k| k.key);
            let refs: Vec<&v1::TranscriptItem> = before_items.into_iter().map(|k| k.item).collect();
            before_text = collect_before_lookaround(&refs, first.item);
        }
        if need_after_scan {
            let mut after_items: Vec<Keyed<'_>> = after_heap
                .into_iter()
                .filter(|k| barrier_after.is_none_or(|barrier| k.key < barrier))
                .collect();
            after_items.sort_unstable_by_key(|k| k.key);
            let refs: Vec<&v1::TranscriptItem> = after_items.into_iter().map(|k| k.item).collect();
            after_text = collect_after_lookaround(&refs, last.item);
        }
    }

    let rows = page
        .into_iter()
        .map(|entry| SnapshotRow::from_item(entry.item))
        .collect();
    TranscriptWindow {
        thread_id: thread_id.to_owned(),
        before_text,
        rows,
        after_text,
        newest,
    }
}

fn render_transcript_window(
    window: &TranscriptWindow,
    bounds: &v1::TranscriptReadBounds,
) -> Result<Value, Status> {
    let max_tokens = bounds.max_tokens.unwrap_or(MAX_TRANSCRIPT_READ_TOKENS) as usize;
    let fits =
        |items: &[Value]| page_tokens_for(&window.thread_id, items, window.newest) <= max_tokens;
    let texts = redact_window_texts(&window.before_text, &window.rows, &window.after_text);
    let mut items: Vec<Value> = Vec::with_capacity(window.rows.len());
    for (row, text) in window.rows.iter().zip(texts) {
        let rendered = render_snapshot_row(row, text);
        items.push(rendered);
        if fits(&items) {
            continue;
        }
        let mut rendered = items.pop().expect("just pushed");
        if !items.is_empty() {
            break;
        }
        shrink_to_budget(&mut rendered, |item| fits(std::slice::from_ref(item)));
        if !fits(std::slice::from_ref(&rendered)) {
            return Err(Status::invalid_argument(
                "max_tokens is too small for one item of this thread",
            ));
        }
        items.push(rendered);
        break;
    }
    Ok(page_value(&window.thread_id, items, window.newest))
}

fn page_next_after(items: &[Value], newest: Option<u64>) -> Option<u64> {
    let last = items.last().and_then(|item| item["ordinal"].as_u64());
    let more = last.zip(newest).is_some_and(|(last, newest)| newest > last);
    last.filter(|_| more)
}

/// The exact JSON the MCP serves; `next_after_ordinal` is set while rows newer than the page remain.
///
/// All fields emitted here (`items`, `next_after_ordinal`, `thread_id`) and every field on each
/// element of `items` count toward `max_tokens`.
fn page_value(thread_id: &str, items: Vec<Value>, newest: Option<u64>) -> Value {
    let next = page_next_after(&items, newest);
    json!({
        "thread_id": thread_id,
        "items": items,
        "next_after_ordinal": next,
    })
}

/// Borrowed mirror of [`page_value`] with identical alphabetical key order so budget checks avoid
/// cloning `items` while matching the serialized MCP JSON byte-for-byte.
#[derive(Serialize)]
struct PageView<'a> {
    items: &'a [Value],
    next_after_ordinal: Option<u64>,
    thread_id: &'a str,
}

fn page_tokens_for(thread_id: &str, items: &[Value], newest: Option<u64>) -> usize {
    let view = PageView {
        items,
        next_after_ordinal: page_next_after(items, newest),
        thread_id,
    };
    let serialized = serde_json::to_string(&view).unwrap_or_default();
    estimate_tokens(&serialized)
}

#[cfg(test)]
fn page_tokens(page: &Value) -> usize {
    estimate_tokens(&page.to_string())
}

/// Cuts a lone oversized item, `text` first and then string metadata ids (keeping `kind`,
/// `ordinal`, and `truncated: true`), so every page fits `max_tokens` and the cursor advances.
fn shrink_to_budget(item: &mut Value, fits: impl Fn(&Value) -> bool) {
    item["truncated"] = Value::Bool(true);
    let text = item
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut keep = text.len();
    while !fits(item) && keep > 0 {
        keep /= 2;
        while !text.is_char_boundary(keep) {
            keep -= 1;
        }
        item["text"] = Value::from(&text[..keep]);
    }
    if fits(item) {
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

/// The longest bearer `McpTokenAuthority` mints: prefix, hyphenated UUIDv7 token id, `:`, hex HMAC-SHA256.
pub const MAX_AGENT_BEARER_LEN: usize = super::AGENT_TOKEN_PREFIX.len()
    + uuid::fmt::Hyphenated::LENGTH
    + 1
    + 2 * <<sha2::Sha256 as sha2::digest::OutputSizeUser>::OutputSize as sha2::digest::typenum::Unsigned>::USIZE;

fn redact_stream_ranges(stream: &str, rows: &[Range<usize>]) -> Vec<String> {
    let spans: Vec<Range<usize>> = bearer_spans(stream).collect();
    rows.iter()
        .map(|row| {
            if row.is_empty() {
                return String::new();
            }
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

fn redact_window_texts(before: &str, rows: &[SnapshotRow], after: &str) -> Vec<String> {
    if rows.is_empty() {
        return Vec::new();
    }
    let mut stream = String::with_capacity(
        before.len() + after.len() + rows.iter().map(|r| r.body_text().len() + 1).sum::<usize>(),
    );
    stream.push_str(before);
    let mut ranges = Vec::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        if idx > 0 && !same_snapshot_stream(&rows[idx - 1], row) {
            stream.push('\0');
        }
        let at = stream.len();
        stream.push_str(row.body_text());
        ranges.push(at..stream.len());
    }
    stream.push_str(after);
    redact_stream_ranges(&stream, &ranges)
}

/// The redacted text of each row in `page`, masking bearers that span same-stream row or page
/// boundaries while keeping independent rows delimited.
#[cfg(test)]
fn redacted_texts(thread: &[&v1::TranscriptItem], page: Range<usize>) -> Vec<String> {
    if page.is_empty() {
        return Vec::new();
    }
    let (stream, rows) = bearer_stream(thread, page);
    redact_stream_ranges(&stream, &rows)
}

/// The page's texts between the at most `MAX_AGENT_BEARER_LEN` neighbouring bytes on each side a
/// bearer crossing the page edge can occupy, and each page row's range in it. Independent rows are
/// separated by `\0` so a bearer never bleeds across non-continuation rows.
#[cfg(test)]
fn bearer_stream(
    thread: &[&v1::TranscriptItem],
    page: Range<usize>,
) -> (String, Vec<Range<usize>>) {
    if page.is_empty() {
        return (String::new(), Vec::new());
    }
    let first = thread[page.start];
    let last = thread[page.end - 1];
    let before = collect_before_lookaround(&thread[..page.start], first);
    let after = collect_after_lookaround(&thread[page.end..], last);
    let mut stream = before;
    let slice = &thread[page];
    let mut rows = Vec::with_capacity(slice.len());
    for (idx, row) in slice.iter().enumerate() {
        if idx > 0 && !same_text_stream(slice[idx - 1], row) {
            stream.push('\0');
        }
        let at = stream.len();
        stream.push_str(body_text(row));
        rows.push(at..stream.len());
    }
    stream.push_str(&after);
    (stream, rows)
}

/// The free-text body of a row: `Body::Text` may be chunked across consecutive rows of the same
/// turn and speaker; other kinds carry independent single-row text.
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

fn render_snapshot_row(row: &SnapshotRow, text: String) -> Value {
    let mut out = Map::new();
    out.insert("ordinal".into(), row.ordinal.into());
    out.insert(
        "turn_id".into(),
        redact_bearers(&row.turn_id).into_owned().into(),
    );
    let mut field = |key: &str, value: &str| {
        out.insert(key.into(), redact_bearers(value).into_owned().into());
    };
    let (kind, has_text) = match &row.body {
        SnapshotBody::Text { author_id, .. } => {
            field("author_id", author_id);
            ("text", true)
        }
        SnapshotBody::Tool { tool_key, .. } => {
            field("tool_key", tool_key);
            ("tool", true)
        }
        SnapshotBody::Spawn {
            child_agent_id,
            role_key,
            ..
        } => {
            field("child_agent_id", child_agent_id);
            field("role_key", role_key);
            ("spawn", true)
        }
        SnapshotBody::Approval { request_id, .. } => {
            field("request_id", request_id);
            ("approval", true)
        }
        SnapshotBody::Marker { marker_id, .. } => {
            field("marker_id", marker_id);
            ("marker", true)
        }
        SnapshotBody::Evidence { ref_id } => {
            field("ref_id", ref_id);
            ("evidence", false)
        }
        SnapshotBody::Handoff {
            from_account_key,
            to_account_key,
        } => {
            field("from_account_key", from_account_key);
            field("to_account_key", to_account_key);
            ("handoff", false)
        }
        SnapshotBody::Empty => ("empty", false),
    };
    out.insert("kind".into(), kind.into());
    if has_text {
        out.insert("text".into(), text.into());
    }
    Value::Object(out)
}

#[cfg(test)]
fn render_item(item: &v1::TranscriptItem, text: String) -> Value {
    render_snapshot_row(&SnapshotRow::from_item(item), text)
}

/// The smallest `max_tokens` a transcript page accepts: a page of one fully shrunk item of a minted
/// (`thread-<agent id>`) thread fits it, counting the entire serialized JSON response envelope and
/// rendered item fields (see [`read_transcript`]).
pub const MIN_TRANSCRIPT_READ_TOKENS: u32 = 256;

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

fn ts_from_ms(ms: i64) -> prost_types::Timestamp {
    let seconds = ms.div_euclid(1_000);
    let nanos = (ms.rem_euclid(1_000) * 1_000_000) as i32;
    prost_types::Timestamp { seconds, nanos }
}

fn read_cut_from_sql(sql: &rusqlite::Connection) -> Result<ReadCut, DaemonError> {
    use rusqlite::OptionalExtension;
    let Some((env, epoch)): Option<(String, String)> = sql
        .query_row(
            "SELECT environment_id, stream_epoch FROM environment WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
    else {
        return Ok(ReadCut {
            env: String::new(),
            epoch: String::new(),
            head: 0,
        });
    };
    let head: i64 = sql.query_row(
        "SELECT COALESCE(MAX(cursor), 0) FROM event_log WHERE environment_id = ?1 AND stream_epoch = ?2",
        rusqlite::params![&env, &epoch],
        |row| row.get(0),
    )?;
    Ok(ReadCut {
        env,
        epoch,
        head: head.max(0) as u64,
    })
}

fn paging_status_to_daemon_error(status: Status) -> DaemonError {
    match status.code() {
        tonic::Code::Unimplemented => DaemonError::Unsupported(status.message().to_owned()),
        tonic::Code::NotFound => DaemonError::Rejected(not_found()),
        tonic::Code::FailedPrecondition => DaemonError::Rejected(issue(IssueCode::SnapshotExpired)),
        _ => DaemonError::Invalid(status.message().to_owned()),
    }
}

fn query_thread_read_grants(
    sql: &rusqlite::Connection,
    env: &str,
    agent_filter: Option<(&str, &str)>,
    target_thread: Option<&str>,
    target_mission: Option<&str>,
) -> Result<Vec<(String, v1::ThreadReadGrant)>, DaemonError> {
    let (agent_id, principal) = match agent_filter {
        Some((agent_id, principal)) => (Some(agent_id), Some(principal)),
        None => (None, None),
    };
    let mut stmt = sql.prepare(
        "SELECT grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id,
                target_mission_id, created_at_ms, revoked_at_ms, revoked_by
         FROM thread_read_grants
         WHERE (?1 IS NULL
                OR (grantee_kind = 'agent' AND grantee_id = ?1)
                OR (grantee_kind = 'principal' AND grantee_id = ?2))
           AND (?3 IS NULL OR target_thread_id = ?3)
           AND (?4 IS NULL OR target_mission_id = ?4)
         ORDER BY grant_id ASC",
    )?;
    let mut rows = stmt.query(rusqlite::params![
        agent_id,
        principal,
        target_thread,
        target_mission
    ])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let grant_id: String = row.get(0)?;
        let granted_by: String = row.get(1)?;
        let kind_str: String = row.get(2)?;
        let grantee_id: String = row.get(3)?;
        let thread_id: String = row.get(4)?;
        let mission_id: String = row.get(5)?;
        let created_at_ms: i64 = row.get(6)?;
        let revoked_at_ms: Option<i64> = row.get(7)?;
        let revoked_by: Option<String> = row.get(8)?;
        let grantee_kind = match kind_str.as_str() {
            "agent" => v1::ThreadReadGranteeKind::Agent as i32,
            "principal" => v1::ThreadReadGranteeKind::Principal as i32,
            other => {
                return Err(DaemonError::Invalid(format!(
                    "unknown thread_read_grants grantee_kind {other:?}"
                )));
            }
        };
        let revision = if revoked_at_ms.is_some() { 2 } else { 1 };
        let grant_ref = v1::Ref {
            kind: GRANT_REF_KIND.to_owned(),
            id: grant_id.clone(),
            revision,
            environment_id: env.to_owned(),
        };
        out.push((
            grant_id,
            v1::ThreadReadGrant {
                r#ref: Some(grant_ref),
                thread_id,
                grantee_id,
                granted_by,
                created_at: Some(ts_from_ms(created_at_ms)),
                revoked_at: revoked_at_ms.map(ts_from_ms),
                grantee_kind: Some(grantee_kind),
                mission_id,
                revoked_by,
            },
        ));
    }
    Ok(out)
}

/// Lists `thread_read_grants` rows: owner (and paired owner devices) see all grants; an agent sees
/// only grants naming its agent id (`grantee_kind = 'agent'`) or principal (`grantee_kind = 'principal'`).
pub fn list_thread_read_grants(
    sql: &rusqlite::Connection,
    actor: &crate::daemon::Actor,
    request: &akort_proto::v1::ListThreadReadGrantsRequest,
) -> Result<akort_proto::v1::ListThreadReadGrantsResponse, crate::error::DaemonError> {
    let cut = read_cut_from_sql(sql)?;
    let target_thread = request
        .window
        .as_ref()
        .and_then(|window| window.target.as_ref())
        .and_then(|target| target.entity_id.as_deref())
        .filter(|id| !id.is_empty());
    let target_mission = request
        .window
        .as_ref()
        .and_then(|window| window.target.as_ref())
        .and_then(|target| target.mission_id.as_deref())
        .filter(|id| !id.is_empty());
    let (agent_filter, scope_actor) = match &actor.kind {
        ActorKind::Owner | ActorKind::Device => (None, "owner".to_owned()),
        ActorKind::Agent { agent_id, .. } => (
            Some((agent_id.as_str(), actor.principal.as_str())),
            format!("agent:{agent_id}:{}", actor.principal),
        ),
    };
    let owned =
        query_thread_read_grants(sql, &cut.env, agent_filter, target_thread, target_mission)?;
    let scope = format!(
        "thread_read_grants:{scope_actor}:{}:{}",
        target_thread.unwrap_or(""),
        target_mission.unwrap_or(""),
    );
    let row_refs: Vec<(String, &v1::ThreadReadGrant)> = owned
        .iter()
        .map(|(grant_id, row)| (grant_id.clone(), row))
        .collect();
    let (rows, page) = crate::paging::page(&cut, request.window.as_ref(), &scope, row_refs)
        .map_err(paging_status_to_daemon_error)?;
    Ok(v1::ListThreadReadGrantsResponse {
        rows,
        page: Some(page),
        at: Some(cut.cursor()),
    })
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
        let thread_id = format!("thread-agent-{}", uuid::Uuid::now_v7());
        let page = |item: &Value| page_value(&thread_id, vec![item.clone()], Some(u64::MAX));
        for body in bodies {
            let item = v1::TranscriptItem {
                ordinal: u64::MAX - 1,
                turn_id: long.clone(),
                body: Some(body),
                ..Default::default()
            };
            let mut rendered = render_item(&item, body_text(&item).to_owned());
            shrink_to_budget(&mut rendered, |item| page_tokens(&page(item)) <= budget);
            let served = page(&rendered);
            assert!(
                page_tokens(&served) <= budget,
                "{} tokens: {served}",
                page_tokens(&served)
            );
        }
    }

    fn text_rows(texts: &[String]) -> Vec<v1::TranscriptItem> {
        texts
            .iter()
            .map(|text| v1::TranscriptItem {
                body: Some(Body::Text(v1::TextSegment {
                    text: text.clone(),
                    ..Default::default()
                })),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn read_transcript_max_bearer_len_matches_a_minted_bearer() {
        let bearer = format!(
            "{}{}:{}",
            super::super::AGENT_TOKEN_PREFIX,
            uuid::Uuid::now_v7(),
            "ab".repeat(32)
        );
        assert!(crate::authz::parse_agent_bearer(&bearer).is_some());
        assert_eq!(bearer.len(), MAX_AGENT_BEARER_LEN);
    }

    #[test]
    fn read_transcript_lookaround_is_bounded_by_the_bearer_length() {
        let run = "a".repeat(1 << 20);
        let items = text_rows(&[
            run.clone(),
            run.clone(),
            "page".to_owned(),
            run.clone(),
            run,
        ]);
        let thread: Vec<&v1::TranscriptItem> = items.iter().collect();
        let (stream, rows) = bearer_stream(&thread, 2..3);
        assert_eq!(&stream[rows[0].clone()], "page");
        assert!(
            stream.len() <= "page".len() + 2 * MAX_AGENT_BEARER_LEN,
            "copied {} bytes",
            stream.len()
        );
    }

    #[test]
    fn read_transcript_masks_a_bearer_reaching_the_lookaround_edge() {
        let secret = format!(
            "{}{}:{}",
            super::super::AGENT_TOKEN_PREFIX,
            "0198b1c0-0000-7000-8000-000000000000",
            "cd".repeat(32)
        );
        let (head, tail) = secret.split_at(1);
        let items = text_rows(&[
            format!("{}{head}", "z".repeat(1 << 16)),
            tail[..tail.len() - 1].to_owned(),
            format!("{}{}", &tail[tail.len() - 1..], "q".repeat(1 << 16)),
        ]);
        let thread: Vec<&v1::TranscriptItem> = items.iter().collect();
        for page in [1..2, 2..3, 0..1] {
            let texts = redacted_texts(&thread, page.clone());
            assert!(
                texts.iter().all(|text| !text.contains("cdcd")),
                "{page:?}: leaked"
            );
        }
        assert_eq!(redacted_texts(&thread, 1..2), ["[redacted]"]);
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

    #[test]
    fn page_tokens_for_matches_serialized_page_value_byte_for_byte() {
        let items = vec![
            json!({ "ordinal": 1, "kind": "text", "turn_id": "t1", "author_id": "a1", "text": "hello" }),
            json!({ "ordinal": 2, "kind": "tool", "turn_id": "t1", "tool_key": "bash", "text": "ok" }),
        ];
        for newest in [None, Some(2), Some(5)] {
            let expected = page_value("thread-1", items.clone(), newest).to_string();
            let view = PageView {
                items: &items,
                next_after_ordinal: page_next_after(&items, newest),
                thread_id: "thread-1",
            };
            assert_eq!(serde_json::to_string(&view).expect("serialize"), expected);
            assert_eq!(
                page_tokens_for("thread-1", &items, newest),
                estimate_tokens(&expected)
            );
        }
    }

    #[test]
    fn redacted_texts_preserves_independent_rows_across_all_boundaries() {
        let text_item =
            |turn: &str, author: &str, role: Option<i32>, text: &str| v1::TranscriptItem {
                turn_id: turn.to_owned(),
                body: Some(Body::Text(v1::TextSegment {
                    author_id: author.to_owned(),
                    author_role: role,
                    text: text.to_owned(),
                    ..Default::default()
                })),
                ..Default::default()
            };
        let items = vec![
            text_item("t1", "a1", Some(1), "akort-agent:tok-1:abcd"),
            v1::TranscriptItem {
                turn_id: "t1".to_owned(),
                body: Some(Body::Tool(v1::ToolSummary {
                    tool_key: "bash".to_owned(),
                    summary: "tool-intact".to_owned(),
                    ..Default::default()
                })),
                ..Default::default()
            },
            v1::TranscriptItem {
                turn_id: "t1".to_owned(),
                body: Some(Body::Spawn(v1::SpawnNotice {
                    child_agent_id: "c1".to_owned(),
                    role_key: "tester".to_owned(),
                    title: "spawn-intact".to_owned(),
                })),
                ..Default::default()
            },
            v1::TranscriptItem {
                turn_id: "t1".to_owned(),
                body: Some(Body::Approval(v1::ApprovalNotice {
                    request_id: "r1".to_owned(),
                    summary: "approval-intact".to_owned(),
                })),
                ..Default::default()
            },
            v1::TranscriptItem {
                turn_id: "t1".to_owned(),
                body: Some(Body::Marker(v1::MarkerNotice {
                    marker_id: "m1".to_owned(),
                    label: "marker-intact".to_owned(),
                })),
                ..Default::default()
            },
            text_item("t1", "a1", Some(1), "akort-agent:tok-2:ef01"),
            v1::TranscriptItem {
                turn_id: "t1".to_owned(),
                body: Some(Body::Evidence(v1::Ref {
                    id: "ev-1".to_owned(),
                    ..Default::default()
                })),
                ..Default::default()
            },
            text_item("t1", "a1", Some(1), "after-evidence"),
            text_item("t1", "a1", Some(1), "akort-agent:tok-3:2345"),
            text_item("t2", "a1", Some(1), "different-turn"),
            text_item("t2", "a1", Some(1), "akort-agent:tok-4:6789"),
            text_item("t2", "a2", Some(1), "different-author"),
            text_item("t2", "a2", Some(1), "akort-agent:tok-5:aaaa"),
            text_item("t2", "a2", Some(2), "different-role"),
        ];
        let thread: Vec<&v1::TranscriptItem> = items.iter().collect();
        let whole = redacted_texts(&thread, 0..thread.len());
        assert_eq!(whole[0], "[redacted]");
        assert_eq!(whole[1], "tool-intact");
        assert_eq!(whole[2], "spawn-intact");
        assert_eq!(whole[3], "approval-intact");
        assert_eq!(whole[4], "marker-intact");
        assert_eq!(whole[5], "[redacted]");
        assert_eq!(whole[6], "");
        assert_eq!(whole[7], "after-evidence");
        assert_eq!(whole[8], "[redacted]");
        assert_eq!(whole[9], "different-turn");
        assert_eq!(whole[10], "[redacted]");
        assert_eq!(whole[11], "different-author");
        assert_eq!(whole[12], "[redacted]");
        assert_eq!(whole[13], "different-role");

        for (idx, expected) in whole.iter().enumerate() {
            let single = redacted_texts(&thread, idx..idx + 1);
            assert_eq!(&single[0], expected, "row {idx} diverged on 1-row page");
        }
    }

    #[test]
    fn empty_rows_do_not_allocate_or_inject_redacted_markers() {
        let mut items: Vec<v1::TranscriptItem> = (0..10_000)
            .map(|_| v1::TranscriptItem {
                body: Some(Body::Text(v1::TextSegment {
                    text: String::new(),
                    ..Default::default()
                })),
                ..Default::default()
            })
            .collect();
        items.push(v1::TranscriptItem {
            body: Some(Body::Text(v1::TextSegment {
                text: "a akort-agent:tok:0123".to_owned(),
                ..Default::default()
            })),
            ..Default::default()
        });
        items.push(v1::TranscriptItem {
            body: Some(Body::Text(v1::TextSegment {
                text: String::new(),
                ..Default::default()
            })),
            ..Default::default()
        });
        items.push(v1::TranscriptItem {
            body: Some(Body::Text(v1::TextSegment {
                text: "4567 b".to_owned(),
                ..Default::default()
            })),
            ..Default::default()
        });
        items.extend((0..10_000).map(|_| v1::TranscriptItem {
            body: Some(Body::Text(v1::TextSegment {
                text: String::new(),
                ..Default::default()
            })),
            ..Default::default()
        }));
        let thread: Vec<&v1::TranscriptItem> = items.iter().collect();
        let (stream, rows) = bearer_stream(&thread, 10_000..10_003);
        assert_eq!(stream, "a akort-agent:tok:01234567 b");
        assert_eq!(rows[1].len(), 0);
        let redacted = redacted_texts(&thread, 10_000..10_003);
        assert_eq!(redacted, ["a [redacted]", "", "[redacted] b"]);
        assert!(redacted_texts(&thread, 5..5).is_empty());
    }

    #[test]
    fn select_transcript_window_bounds_work_across_start_modes() {
        let mut state = DaemonState::default();
        for ordinal in 1..=500_u64 {
            let id = format!("ti-{ordinal:04}");
            state.tables.transcript.insert(
                id.clone(),
                v1::TranscriptItem {
                    r#ref: Some(v1::Ref {
                        kind: "transcript".into(),
                        id,
                        revision: 1,
                        environment_id: "env".into(),
                    }),
                    thread_id: "thread-big".into(),
                    turn_id: "turn-1".into(),
                    ordinal,
                    body: Some(Body::Text(v1::TextSegment {
                        author_id: "agent-1".into(),
                        text: format!("msg-{ordinal}"),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            );
        }
        // Unrelated thread rows must be ignored cleanly.
        state.tables.transcript.insert(
            "other-1".into(),
            v1::TranscriptItem {
                thread_id: "thread-other".into(),
                ordinal: 999,
                ..Default::default()
            },
        );
        let first = select_transcript_window(
            &state,
            "thread-big",
            &v1::TranscriptReadBounds {
                start: None,
                max_items: Some(4),
                max_tokens: None,
            },
        );
        let first_ords: Vec<u64> = first.rows.iter().map(|r| r.ordinal).collect();
        assert_eq!(first_ords, [1, 2, 3, 4]);
        assert_eq!(first.newest, Some(500));
        assert!(first.before_text.is_empty());

        let after = select_transcript_window(
            &state,
            "thread-big",
            &v1::TranscriptReadBounds {
                start: Some(Start::AfterOrdinal(250)),
                max_items: Some(3),
                max_tokens: None,
            },
        );
        let after_ords: Vec<u64> = after.rows.iter().map(|r| r.ordinal).collect();
        assert_eq!(after_ords, [251, 252, 253]);
        assert_eq!(after.newest, Some(500));

        let tail = select_transcript_window(
            &state,
            "thread-big",
            &v1::TranscriptReadBounds {
                start: Some(Start::Tail(10)),
                max_items: Some(4),
                max_tokens: None,
            },
        );
        let tail_ords: Vec<u64> = tail.rows.iter().map(|r| r.ordinal).collect();
        assert_eq!(tail_ords, [491, 492, 493, 494]);
        assert_eq!(tail.newest, Some(500));
    }

    #[test]
    fn authorize_denials_execute_grant_queries_uniformly_for_unknown_and_existing_targets() {
        let mut state = DaemonState::default();
        let insert_agent = |state: &mut DaemonState, id: &str, thread: &str, mission: &str| {
            state.tables.agents.insert(
                id.to_owned(),
                v1::Agent {
                    r#ref: Some(v1::Ref {
                        kind: "agents".into(),
                        id: id.to_owned(),
                        revision: 1,
                        environment_id: "env".into(),
                    }),
                    thread_id: thread.to_owned(),
                    role_key: "lead".into(),
                    ..Default::default()
                },
            );
            state.internal.agents.insert(
                id.to_owned(),
                crate::state::AgentMeta {
                    mission_id: mission.to_owned(),
                    turn_id: "turn-1".into(),
                    turn_generation: 1,
                    ..Default::default()
                },
            );
            state.tables.pins.insert(
                id.to_owned(),
                v1::Pin {
                    agent_id: id.to_owned(),
                    generation: 1,
                    ..Default::default()
                },
            );
        };
        insert_agent(&mut state, "agent-caller", "thread-caller", "mission-a");
        insert_agent(
            &mut state,
            "agent-same-hidden",
            "thread-same-hidden",
            "mission-a",
        );
        insert_agent(
            &mut state,
            "agent-other-mission",
            "thread-other-mission",
            "mission-b",
        );
        for mission in ["mission-a", "mission-b"] {
            state.internal.missions.insert(
                mission.to_owned(),
                crate::state::MissionMeta {
                    owner_epoch: 1,
                    ..Default::default()
                },
            );
        }
        let actor = Actor::agent("tok-caller", "agent-caller", "lead", "mission-a", 1, 1);
        let targets = [
            TranscriptTarget::Agent("agent-unknown".into()),
            TranscriptTarget::Thread("thread-unknown".into()),
            TranscriptTarget::Agent("agent-same-hidden".into()),
            TranscriptTarget::Thread("thread-same-hidden".into()),
            TranscriptTarget::Agent("agent-other-mission".into()),
            TranscriptTarget::Thread("thread-other-mission".into()),
        ];
        crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            tx.sql
                .execute(
                    "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                     VALUES ('tok-caller', 'agent-caller', 'lead', 'mission-a', 1, 1, 'deadbeef', 0)",
                    [],
                )
                .expect("seed token");
            let mut denied_msg: Option<String> = None;
            for target in &targets {
                let err = authorize_cross_mission_read(tx.sql, tx.state(), &actor, target)
                    .expect_err("all targets denied");
                assert_eq!(err.code(), tonic::Code::PermissionDenied, "{target:?}");
                match &denied_msg {
                    Some(prev) => assert_eq!(err.message(), prev, "{target:?}"),
                    None => denied_msg = Some(err.message().to_owned()),
                }
            }
            // Drop thread_read_grants to prove every denial path executes the SQL grant lookup
            // uniformly rather than short-circuiting on unknown or same-mission targets.
            tx.sql
                .execute("DROP TABLE thread_read_grants", [])
                .expect("drop grants table");
            for target in &targets {
                let err = authorize_cross_mission_read(tx.sql, tx.state(), &actor, target)
                    .expect_err("must reach SQL grant query");
                assert_eq!(
                    err.code(),
                    tonic::Code::Internal,
                    "{target:?} short-circuited before SQL grant lookup: {err:?}"
                );
            }
            Ok(())
        })
        .expect("detached")
        .expect("ok");
    }

    #[test]
    fn list_thread_read_grants_enforces_actor_scope_filters_and_token_binding() {
        let mut state = DaemonState::default();
        crate::storage::run_detached(&mut state, "env-1", chrono::Utc::now(), |tx| {
            tx.sql
                .execute(
                    "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at)
                     VALUES (1, 'env-1', 'epoch-1', '2026-01-01T00:00:00Z')",
                    [],
                )
                .expect("seed env");
            let seed = |id: &str, kind: &str, grantee: &str, thread: &str, mission: &str| {
                insert_thread_read_grant(
                    tx.sql,
                    &ThreadReadGrant {
                        grant_id: id.into(),
                        grantor_principal: "owner".into(),
                        grantee_kind: kind.into(),
                        grantee_id: grantee.into(),
                        target_thread_id: thread.into(),
                        target_mission_id: mission.into(),
                        created_at_ms: 1_700_000_000_123,
                    },
                )
                .expect("insert");
            };
            seed("trg-01", "agent", "agent-a", "thread-1", "mission-1");
            seed("trg-02", "principal", "agent-a", "thread-2", "mission-2");
            seed("trg-03", "agent", "agent-b", "thread-1", "mission-1");
            revoke_grant_row(tx.sql, "trg-02", "owner", 1_700_000_005_456).expect("revoke");

            let owner = Actor::owner();
            let agent_a = Actor::agent("tok-a", "agent-a", "lead", "mission-x", 1, 1);
            let agent_b = Actor::agent("tok-b", "agent-b", "lead", "mission-x", 1, 1);

            let owner_all = list_thread_read_grants(
                tx.sql,
                &owner,
                &v1::ListThreadReadGrantsRequest { window: None },
            )
            .expect("owner list");
            assert_eq!(owner_all.rows.len(), 3);
            assert_eq!(
                owner_all.rows[1].r#ref.as_ref().expect("ref").revision,
                2,
                "revoked grant has revision 2"
            );
            assert_eq!(
                owner_all.rows[1].revoked_at,
                Some(prost_types::Timestamp {
                    seconds: 1_700_000_005,
                    nanos: 456_000_000,
                })
            );
            assert_eq!(owner_all.rows[1].revoked_by.as_deref(), Some("owner"));
            assert_eq!(
                owner_all.at.as_ref().expect("cursor").environment_id,
                "env-1"
            );

            let a_list = list_thread_read_grants(
                tx.sql,
                &agent_a,
                &v1::ListThreadReadGrantsRequest { window: None },
            )
            .expect("agent_a list");
            let a_ids: Vec<&str> = a_list
                .rows
                .iter()
                .map(|r| r.r#ref.as_ref().expect("ref").id.as_str())
                .collect();
            assert_eq!(a_ids, ["trg-01", "trg-02"]);

            let b_list = list_thread_read_grants(
                tx.sql,
                &agent_b,
                &v1::ListThreadReadGrantsRequest { window: None },
            )
            .expect("agent_b list");
            let b_ids: Vec<&str> = b_list
                .rows
                .iter()
                .map(|r| r.r#ref.as_ref().expect("ref").id.as_str())
                .collect();
            assert_eq!(b_ids, ["trg-03"]);

            // Filter by mission_id.
            let m2 = list_thread_read_grants(
                tx.sql,
                &owner,
                &v1::ListThreadReadGrantsRequest {
                    window: Some(v1::Window {
                        target: Some(v1::Target {
                            mission_id: Some("mission-2".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                },
            )
            .expect("mission filter");
            assert_eq!(m2.rows.len(), 1);
            assert_eq!(m2.rows[0].r#ref.as_ref().expect("ref").id, "trg-02");

            // Page token from owner must be rejected when presented by agent_a.
            let p1 = list_thread_read_grants(
                tx.sql,
                &owner,
                &v1::ListThreadReadGrantsRequest {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: 1,
                            page_token: String::new(),
                        }),
                        ..Default::default()
                    }),
                },
            )
            .expect("owner page 1");
            let token = p1.page.expect("page").next_page_token;
            assert!(!token.is_empty());
            let cross_actor = list_thread_read_grants(
                tx.sql,
                &agent_a,
                &v1::ListThreadReadGrantsRequest {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: 1,
                            page_token: token,
                        }),
                        ..Default::default()
                    }),
                },
            )
            .expect_err("token must be scope-bound to actor");
            assert!(matches!(cross_actor, DaemonError::Invalid(_)));
            Ok(())
        })
        .expect("detached")
        .expect("ok");
    }
}
