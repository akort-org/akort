// SPDX-License-Identifier: AGPL-3.0-only
//! Actor-scoped cross-mission transcript read authorization backed by `thread_read_grants`.

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use akort_proto::v1::transcript_item::Body;
use akort_proto::v1::transcript_read_bounds::Start;
use akort_proto::{MAX_TRANSCRIPT_READ_ITEMS, MAX_TRANSCRIPT_READ_TOKENS};
use prost::Message;
use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::ops::Range;

use serde::Serialize;
use serde_json::{Map, Value, json};
use tonic::Status;

use super::{
    ActorKind, BuiltInTool, ReadScope, Viewer, agent_can_see_thread, authorize_read,
    canonical_agent_mission, canonical_thread_agent, effective_role_class, is_direct_child,
    is_direct_scope_role, is_imported_thread, role_allowlist, verify_actor_active_in_tx,
};
use crate::DaemonError;
use crate::clock::fnv64;
use crate::daemon::{Actor, AkortDaemon};
use crate::error::{Rejection, invalid, issue, not_found, unsupported};
use crate::harness::pool::{bearer_spans, is_bearer_char, redact_bearers};
use crate::mcp::preamble::estimate_tokens;
use crate::paging::{DEFAULT_PAGE_SIZE, MAX_PAGE_BYTES, MAX_PAGE_SIZE, ReadCut};
use crate::state::{DaemonState, ref_id};
use crate::storage::{
    Accepted, Decision, ThreadReadGrant, Tx, active_thread_read_grant, insert_thread_read_grant,
    revoke_thread_read_grant as revoke_grant_row,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptTarget {
    Agent(String),
    Thread(String),
}

/// One bounded, bearer-redacted transcript page plus its coherent read cursor, shared by MCP
/// `read_transcript` and the gRPC `ListTranscript(bounds)` adapter (`F235`).
#[derive(Debug, Clone)]
pub struct BoundedTranscriptPage {
    pub thread_id: String,
    /// Canonical `v1::TranscriptItem` rows sized to `bounds`, preserving each row's `ref`,
    /// `thread_id`, `wave_id`, `ordinal`, and `occurred_at` with bearers redacted and any lone
    /// oversized item truncated to match the budgeted MCP payload.
    pub rows: Vec<v1::TranscriptItem>,
    /// The rendered MCP JSON payload (`items`, `next_after_ordinal`, `thread_id`), sized to
    /// `bounds.max_tokens` before MCP gateway `next_step`/envelope wrapping.
    pub mcp_payload: Value,
    /// Set while rows newer than the returned page exist; resume with `bounds.after_ordinal`.
    pub next_after_ordinal: Option<u64>,
    /// Committed cursor pinned alongside authorization in the same WAL read snapshot.
    pub at: v1::Cursor,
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

/// Authorizes and reads one bounded page in a single WAL snapshot, returning both canonical
/// redacted `v1::TranscriptItem` rows + read cursor (`at`) and the sized MCP JSON payload.
///
/// The shared `DaemonState` read lock is held ONLY to pin the SQLite WAL snapshot (`read_cut_from_sql`)
/// and authorize the caller (`authorize_cross_mission_read`), then released immediately before any
/// transcript row is read from SQLite `entities`. Redaction, JSON rendering, token budgeting, and
/// truncation run after both the read lock and SQLite transaction are released.
///
/// `bounds.max_tokens` (from [`MIN_TRANSCRIPT_READ_TOKENS`] up to `MAX_TRANSCRIPT_READ_TOKENS`)
/// budgets the serialized transcript payload JSON (`estimate_tokens`), including:
/// - Transcript payload envelope fields: `items`, `next_after_ordinal`, `thread_id`.
/// - Per-item rendered fields: `ordinal`, `turn_id`, `kind`, optional `text` (`text`, `tool`,
///   `spawn`, `approval`, `marker`), optional `truncated: true`, and kind-specific string metadata
///   (`author_id`, `tool_key`, `child_agent_id`, `role_key`, `request_id`, `marker_id`, `ref_id`,
///   `from_account_key`, `to_account_key`).
///
/// Unrendered proto fields (`ref`, `wave_id`, `occurred_at`, `attachments`, `continuation_ref`,
/// `author_role`, `author_label`) are omitted from the MCP payload and do not count toward
/// `max_tokens`. Outer MCP gateway additions (`next_step`, spill metadata, JSON-RPC /
/// `CallToolResult` envelope) are applied after sizing and are outside `max_tokens`.
pub async fn read_transcript_page(
    daemon: &AkortDaemon,
    actor: &Actor,
    target: TranscriptTarget,
    bounds: v1::TranscriptReadBounds,
) -> Result<BoundedTranscriptPage, Status> {
    read_transcript_page_for_window(daemon, actor, target, bounds, None).await
}

/// [`read_transcript_page`] that refuses `window`'s environment or cut against the pinned SQL cut before reading rows.
pub async fn read_transcript_page_for_window(
    daemon: &AkortDaemon,
    actor: &Actor,
    target: TranscriptTarget,
    bounds: v1::TranscriptReadBounds,
    window: Option<&v1::Window>,
) -> Result<BoundedTranscriptPage, Status> {
    validate_transcript_bounds(&bounds).map_err(Status::invalid_argument)?;
    let state = daemon.store.state.clone();
    let actor = actor.clone();
    let requested = window.cloned();
    let (cut, window) = daemon
        .store
        .read_sql(move |conn| {
            let tx = conn.unchecked_transaction()?;
            // Pin the SQLite WAL snapshot while `state.read()` blocks writer commits, authorize,
            // and drop `state` immediately so zero transcript rows are scanned under the read lock.
            let pinned = {
                let state_guard = state.read();
                let cut = read_cut_from_sql(&tx)?;
                cut.check_window(requested.as_ref()).and_then(|()| {
                    authorize_cross_mission_read(&tx, &state_guard, &actor, &target)
                        .map(|thread_id| (cut, thread_id))
                })
            };
            let result = match pinned {
                Ok((cut, thread_id)) => {
                    let window = select_transcript_window_sql(&tx, &thread_id, &bounds)?;
                    Ok((cut, window))
                }
                Err(status) => Err(status),
            };
            tx.rollback()?;
            Ok(result)
        })
        .await??;
    render_transcript_page(&window, &bounds, cut)
}

/// MCP convenience wrapper over [`read_transcript_page`] returning the budgeted JSON payload.
pub async fn read_transcript(
    daemon: &AkortDaemon,
    actor: &Actor,
    target: TranscriptTarget,
    bounds: v1::TranscriptReadBounds,
) -> Result<Value, Status> {
    Ok(read_transcript_page(daemon, actor, target, bounds)
        .await?
        .mcp_payload)
}

const DUMMY_TARGET_AGENT: &str = "__akort_unknown_agent__";
const DUMMY_TARGET_THREAD: &str = "__akort_unknown_thread__";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct AuthzWork {
    agent_map_lookups: usize,
    thread_comparisons: usize,
    mission_lookups: usize,
    parent_lookups: usize,
    grant_queries: usize,
}

fn resolve_target_counted<'a>(
    state: &'a DaemonState,
    target: &'a TranscriptTarget,
    work: &mut AuthzWork,
) -> Option<(String, &'a str)> {
    match target {
        TranscriptTarget::Agent(agent_id) => {
            work.agent_map_lookups += 1;
            state
                .get::<v1::Agent>(agent_id)
                .filter(|agent| !agent.thread_id.is_empty())
                .map(|agent| (agent.thread_id.clone(), agent_id.as_str()))
        }
        TranscriptTarget::Thread(thread_id) => {
            // Compare every agent's thread_id unconditionally (never short-circuit after a hit)
            // so table position and existence do not change comparison work.
            let mut owner = None;
            for (id, agent) in &state.tables.agents {
                work.thread_comparisons += 1;
                let matched = agent.thread_id == *thread_id;
                if matched && owner.is_none() {
                    owner = Some(id.as_str());
                }
            }
            owner.map(|owner| (thread_id.clone(), owner))
        }
    }
}

/// Resolves `target` to its canonical thread id if `actor` may read it.
///
/// For agent callers, caller-only token/fence/capability checks run before target resolution,
/// `Thread` target resolution compares every agent's `thread_id` unconditionally without
/// short-circuiting, and mission, parent (`is_direct_child`), and both SQLite grant lookups always
/// execute on real or dummy target metadata before deciding so denials cannot leak target
/// existence through timing.
pub fn authorize_cross_mission_read(
    conn: &rusqlite::Connection,
    state: &DaemonState,
    actor: &Actor,
    target: &TranscriptTarget,
) -> Result<String, Status> {
    authorize_cross_mission_read_with_work(conn, state, actor, target).0
}

fn authorize_cross_mission_read_with_work(
    conn: &rusqlite::Connection,
    state: &DaemonState,
    actor: &Actor,
    target: &TranscriptTarget,
) -> (Result<String, Status>, AuthzWork) {
    let mut work = AuthzWork::default();
    if verify_actor_active_in_tx(conn, state, actor).is_err() {
        return (Err(denied()), work);
    }
    if matches!(actor.kind, ActorKind::Bridge { .. }) {
        return (Err(denied()), work);
    }
    let ActorKind::Agent {
        agent_id,
        role_key,
        mission_id,
        ..
    } = &actor.kind
    else {
        if let Some(result) = imported_read(state, &Viewer::new(actor, None, None), target) {
            return (result, work);
        }
        let found = resolve_target_counted(state, target, &mut work);
        return (
            found.map(|(thread_id, _)| thread_id).ok_or_else(denied),
            work,
        );
    };
    let viewer = Viewer::new(
        actor,
        effective_role_class(conn, role_key),
        role_allowlist(conn, role_key),
    );
    // Caller-only fence verification (thread_id: None never invokes canonical_thread_agent).
    if authorize_read(state, &viewer, &ReadScope::Thread { thread_id: None }).is_err() {
        return (Err(denied()), work);
    }
    // Re-read in this snapshot: an `UpdateRole` that lands after MCP admission must still deny.
    if !viewer.has(BuiltInTool::SubtreeRead) {
        return (Err(denied()), work);
    }
    if let Some(result) = imported_read(state, &viewer, target) {
        return (result, work);
    }
    let resolved = resolve_target_counted(state, target, &mut work);
    let candidate_owner = resolved
        .as_ref()
        .map_or(DUMMY_TARGET_AGENT, |(_, owner)| *owner);
    let probe_thread = resolved
        .as_ref()
        .map_or(DUMMY_TARGET_THREAD, |(thread_id, _)| thread_id.as_str());
    // Always execute mission lookup, parent lookup, and both SQL grant lookups regardless of
    // hit/miss or mission match so unknown, same-mission, and cross-mission denials perform
    // identical work.
    work.mission_lookups += 1;
    let target_mission = canonical_agent_mission(state, candidate_owner);
    work.parent_lookups += 1;
    let direct_child = is_direct_child(state, agent_id, candidate_owner);
    let is_self = candidate_owner == agent_id;
    let role_permits_peer = match viewer.role {
        Some(role) if is_direct_scope_role(role) => direct_child,
        Some(_) => true,
        None => false,
    };
    let same_mission_visible =
        target_mission == Some(mission_id.as_str()) && (is_self || role_permits_peer);
    work.grant_queries += 1;
    let agent_grant = match active_thread_read_grant(conn, "agent", agent_id, probe_thread) {
        Ok(grant) => grant,
        Err(err) => return (Err(err.into()), work),
    };
    work.grant_queries += 1;
    let principal_grant =
        match active_thread_read_grant(conn, "principal", &actor.principal, probe_thread) {
            Ok(grant) => grant,
            Err(err) => return (Err(err.into()), work),
        };
    let (Some((thread_id, _)), Some(target_mission)) = (resolved, target_mission) else {
        return (Err(denied()), work);
    };
    if target_mission == mission_id {
        return (
            same_mission_visible.then_some(thread_id).ok_or_else(denied),
            work,
        );
    }
    let granted = [agent_grant, principal_grant]
        .into_iter()
        .flatten()
        .any(|grant| grant.target_mission_id == target_mission);
    (granted.then_some(thread_id).ok_or_else(denied), work)
}

/// Imported session threads have no owning agent; their scrubbed import scope decides visibility.
fn imported_read(
    state: &DaemonState,
    viewer: &Viewer<'_>,
    target: &TranscriptTarget,
) -> Option<Result<String, Status>> {
    let TranscriptTarget::Thread(tid) = target else {
        return None;
    };
    is_imported_thread(tid).then(|| {
        agent_can_see_thread(state, viewer, tid)
            .then(|| tid.clone())
            .ok_or_else(denied)
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AttemptKey {
    attempt_key: String,
    turn_id: String,
    author_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AdjacentKey {
    turn_id: String,
    author_id: String,
    author_role: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RowClass {
    /// Streamed agent output from `harness::transcript::write_in_tx` (`transcript-{attempt}-{seq}`):
    /// consecutive `seq` values of the same attempt stay linked across intervening events from
    /// other sources, and break only on a non-Text row of the same attempt (such as `Output::Tool`).
    Attempt { key: AttemptKey, seq: u64 },
    /// Legacy/synthetic `Body::Text` rows without attempt provenance (excluding system and owner
    /// notices): only immediately adjacent matching rows join.
    Adjacent(AdjacentKey),
    /// Independent row (`System` notice, `Owner` message, `Tool`, `Spawn`, `Approval`, `Marker`,
    /// `Evidence`, `Handoff`, or `None`): always redacted strictly standalone.
    Independent,
}

fn parse_attempt_ref(id: &str) -> Option<(&str, u64)> {
    let rest = id.strip_prefix("transcript-")?;
    let (attempt_key, seq_str) = rest.rsplit_once('-')?;
    if attempt_key.is_empty() || seq_str.is_empty() {
        return None;
    }
    let seq = seq_str.parse::<u64>().ok().filter(|n| *n >= 1)?;
    Some((attempt_key, seq))
}

fn classify_row(item: &v1::TranscriptItem) -> RowClass {
    let Some(Body::Text(seg)) = &item.body else {
        return RowClass::Independent;
    };
    let system_role = v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32;
    let owner_role = v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32;
    let agent_role = v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32;
    if matches!(seg.author_role, Some(r) if r == system_role || r == owner_role) {
        return RowClass::Independent;
    }
    if seg.author_role == Some(agent_role) {
        let id = ref_id(&item.r#ref);
        if let Some((attempt_key, seq)) = parse_attempt_ref(&id) {
            return RowClass::Attempt {
                key: AttemptKey {
                    attempt_key: attempt_key.to_owned(),
                    turn_id: item.turn_id.clone(),
                    author_id: seg.author_id.clone(),
                },
                seq,
            };
        }
    }
    RowClass::Adjacent(AdjacentKey {
        turn_id: item.turn_id.clone(),
        author_id: seg.author_id.clone(),
        author_role: seg.author_role,
    })
}

#[derive(Clone)]
struct KeyedBlob {
    key: (u64, usize),
    blob: Vec<u8>,
}

impl PartialEq for KeyedBlob {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for KeyedBlob {}

impl PartialOrd for KeyedBlob {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for KeyedBlob {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

fn peek_text_segment_is_empty(mut buf: &[u8]) -> Option<bool> {
    use prost::encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field};
    let mut non_empty = false;
    while !buf.is_empty() {
        let (tag, wire_type) = decode_key(&mut buf).ok()?;
        if tag == 2 && wire_type == WireType::LengthDelimited {
            let len = decode_varint(&mut buf).ok()? as usize;
            let _ = buf.get(..len)?;
            buf = &buf[len..];
            if len > 0 {
                non_empty = true;
            }
        } else {
            skip_field(wire_type, tag, &mut buf, DecodeContext::default()).ok()?;
        }
    }
    Some(!non_empty)
}

/// Fast zero-allocation protobuf header peek for `v1::TranscriptItem`: extracts `thread_id` (tag 2),
/// `ordinal` (tag 5), and whether the row is an empty `Body::Text` segment (tag 7 with empty text)
/// without decoding `body` strings or `attachments`.
fn peek_transcript_header(mut buf: &[u8]) -> Option<(&str, u64, bool)> {
    use prost::encoding::{DecodeContext, WireType, decode_key, decode_varint, skip_field};
    let mut thread_id: &str = "";
    let mut ordinal: u64 = 0;
    let mut is_empty_text = false;
    while !buf.is_empty() {
        let (tag, wire_type) = decode_key(&mut buf).ok()?;
        match (tag, wire_type) {
            (2, WireType::LengthDelimited) => {
                let len = decode_varint(&mut buf).ok()? as usize;
                let bytes = buf.get(..len)?;
                buf = &buf[len..];
                thread_id = std::str::from_utf8(bytes).ok()?;
            }
            (5, WireType::Varint) => {
                ordinal = decode_varint(&mut buf).ok()?;
            }
            (7, WireType::LengthDelimited) => {
                let len = decode_varint(&mut buf).ok()? as usize;
                let bytes = buf.get(..len)?;
                buf = &buf[len..];
                is_empty_text = peek_text_segment_is_empty(bytes)?;
            }
            _ => {
                skip_field(wire_type, tag, &mut buf, DecodeContext::default()).ok()?;
            }
        }
    }
    Some((thread_id, ordinal, is_empty_text))
}

fn push_smallest_evict(
    heap: &mut BinaryHeap<KeyedBlob>,
    cap: usize,
    entry: KeyedBlob,
) -> Option<KeyedBlob> {
    if cap == 0 {
        return Some(entry);
    }
    if heap.len() < cap {
        heap.push(entry);
        None
    } else if let Some(top) = heap.peek()
        && entry.key < top.key
    {
        let evicted = heap.pop();
        heap.push(entry);
        evicted
    } else {
        Some(entry)
    }
}

fn push_largest_evict(
    heap: &mut BinaryHeap<Reverse<KeyedBlob>>,
    cap: usize,
    entry: KeyedBlob,
) -> Option<KeyedBlob> {
    if cap == 0 {
        return Some(entry);
    }
    if heap.len() < cap {
        heap.push(Reverse(entry));
        None
    } else if let Some(Reverse(top)) = heap.peek()
        && entry.key > top.key
    {
        let evicted = heap.pop().map(|Reverse(k)| k);
        heap.push(Reverse(entry));
        evicted
    } else {
        Some(entry)
    }
}

#[derive(Debug, Default)]
struct RedactionGroup {
    before: String,
    members: Vec<usize>,
    after: String,
}

#[derive(Debug, Clone, Default)]
struct SelectStats {
    entities_visited: usize,
    rows_decoded: usize,
    attempt_lookups: usize,
    scan_vm_steps: i64,
}

struct TranscriptWindow {
    thread_id: String,
    rows: Vec<v1::TranscriptItem>,
    groups: Vec<RedactionGroup>,
    newest: Option<u64>,
}

fn collect_adjacent_before(rows: &[v1::TranscriptItem], anchor_key: &AdjacentKey) -> String {
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut pieces = Vec::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    for row in rows.iter().rev() {
        match classify_row(row) {
            RowClass::Adjacent(ref key) if key == anchor_key => {}
            _ => break,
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

fn collect_adjacent_after(rows: &[v1::TranscriptItem], anchor_key: &AdjacentKey) -> String {
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut pieces = Vec::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    for row in rows {
        match classify_row(row) {
            RowClass::Adjacent(ref key) if key == anchor_key => {}
            _ => break,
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

fn group_needs_before(rows: &[v1::TranscriptItem], members: &[usize]) -> bool {
    for &idx in members {
        let text = body_text(&rows[idx]);
        if text.is_empty() {
            continue;
        }
        return text.chars().next().is_some_and(is_bearer_char);
    }
    false
}

fn group_needs_after(rows: &[v1::TranscriptItem], members: &[usize]) -> bool {
    for &idx in members.iter().rev() {
        let text = body_text(&rows[idx]);
        if text.is_empty() {
            continue;
        }
        return text.chars().next_back().is_some_and(is_bearer_char);
    }
    false
}

fn lookup_attempt_before(
    point_stmt: &mut rusqlite::Statement<'_>,
    thread_id: &str,
    key: &AttemptKey,
    first_seq: u64,
    stats: &mut SelectStats,
) -> Result<String, DaemonError> {
    use rusqlite::OptionalExtension;
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut pieces: Vec<String> = Vec::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    for seq in (1..first_seq).rev() {
        let id = format!("transcript-{}-{seq}", key.attempt_key);
        stats.attempt_lookups += 1;
        let Some(blob): Option<Vec<u8>> =
            point_stmt.query_row([&id], |row| row.get(0)).optional()?
        else {
            break;
        };
        crate::transcript_work::visited();
        crate::transcript_work::decoded();
        let item = v1::TranscriptItem::decode(blob.as_slice())?;
        if item.thread_id != thread_id {
            break;
        }
        match classify_row(&item) {
            RowClass::Attempt {
                key: ref found_key,
                seq: found_seq,
            } if found_key == key && found_seq == seq => {}
            _ => break,
        }
        let text = body_text(&item);
        if text.is_empty() {
            continue;
        }
        let taken = &text[text.ceil_char_boundary(text.len().saturating_sub(need))..];
        if taken.is_empty() {
            break;
        }
        pieces.push(taken.to_owned());
        need -= taken.len();
        if need == 0 || delimited(taken) || taken.len() < text.len() {
            break;
        }
    }
    let mut out = String::new();
    for piece in pieces.into_iter().rev() {
        out.push_str(&piece);
    }
    Ok(out)
}

fn lookup_attempt_after(
    point_stmt: &mut rusqlite::Statement<'_>,
    thread_id: &str,
    key: &AttemptKey,
    last_seq: u64,
    stats: &mut SelectStats,
) -> Result<String, DaemonError> {
    use rusqlite::OptionalExtension;
    let delimited = |text: &str| text.contains(|c| !is_bearer_char(c));
    let mut out = String::new();
    let mut need = MAX_AGENT_BEARER_LEN;
    let mut seq = last_seq;
    while let Some(next_seq) = seq.checked_add(1) {
        seq = next_seq;
        let id = format!("transcript-{}-{seq}", key.attempt_key);
        stats.attempt_lookups += 1;
        let Some(blob): Option<Vec<u8>> =
            point_stmt.query_row([&id], |row| row.get(0)).optional()?
        else {
            break;
        };
        crate::transcript_work::visited();
        crate::transcript_work::decoded();
        let item = v1::TranscriptItem::decode(blob.as_slice())?;
        if item.thread_id != thread_id {
            break;
        }
        match classify_row(&item) {
            RowClass::Attempt {
                key: ref found_key,
                seq: found_seq,
            } if found_key == key && found_seq == seq => {}
            _ => break,
        }
        let text = body_text(&item);
        if text.is_empty() {
            continue;
        }
        let taken = &text[..text.floor_char_boundary(need)];
        if taken.is_empty() {
            break;
        }
        out.push_str(taken);
        need -= taken.len();
        if need == 0 || delimited(taken) || taken.len() < text.len() {
            break;
        }
    }
    Ok(out)
}

struct AttemptGroupMeta {
    group_idx: usize,
    key: AttemptKey,
    first_seq: u64,
    last_seq: u64,
}

fn build_redaction_groups(
    rows: &[v1::TranscriptItem],
    adjacent_before: &[v1::TranscriptItem],
    adjacent_after: &[v1::TranscriptItem],
) -> (Vec<RedactionGroup>, Vec<AttemptGroupMeta>) {
    let mut groups: Vec<RedactionGroup> = Vec::new();
    let mut attempt_groups: Vec<AttemptGroupMeta> = Vec::new();
    let mut open_attempts: HashMap<AttemptKey, usize> = HashMap::new();
    let mut prev_adjacent: Option<(AdjacentKey, usize)> = None;

    for (idx, row) in rows.iter().enumerate() {
        match classify_row(row) {
            RowClass::Attempt { key, seq } => {
                prev_adjacent = None;
                let merged = open_attempts.get(&key).copied().filter(|&meta_idx| {
                    attempt_groups[meta_idx].last_seq.checked_add(1) == Some(seq)
                });
                if let Some(meta_idx) = merged {
                    let meta = &mut attempt_groups[meta_idx];
                    meta.last_seq = seq;
                    groups[meta.group_idx].members.push(idx);
                } else {
                    let group_idx = groups.len();
                    groups.push(RedactionGroup {
                        before: String::new(),
                        members: vec![idx],
                        after: String::new(),
                    });
                    let meta_idx = attempt_groups.len();
                    attempt_groups.push(AttemptGroupMeta {
                        group_idx,
                        key: key.clone(),
                        first_seq: seq,
                        last_seq: seq,
                    });
                    open_attempts.insert(key, meta_idx);
                }
            }
            RowClass::Adjacent(key) => {
                if let Some((prev_key, group_idx)) = &prev_adjacent
                    && *prev_key == key
                {
                    groups[*group_idx].members.push(idx);
                } else {
                    let group_idx = groups.len();
                    groups.push(RedactionGroup {
                        before: String::new(),
                        members: vec![idx],
                        after: String::new(),
                    });
                    prev_adjacent = Some((key, group_idx));
                }
            }
            RowClass::Independent => {
                prev_adjacent = None;
                groups.push(RedactionGroup {
                    before: String::new(),
                    members: vec![idx],
                    after: String::new(),
                });
            }
        }
    }

    // Attach bounded adjacent lookaround only if the leading/trailing row is an `Adjacent` group.
    if let Some(first_row) = rows.first()
        && let RowClass::Adjacent(ref key) = classify_row(first_row)
        && let Some(group) = groups.iter_mut().find(|g| g.members.first() == Some(&0))
        && group_needs_before(rows, &group.members)
    {
        group.before = collect_adjacent_before(adjacent_before, key);
    }
    let last_idx = rows.len().saturating_sub(1);
    if let Some(last_row) = rows.last()
        && let RowClass::Adjacent(ref key) = classify_row(last_row)
        && let Some(group) = groups
            .iter_mut()
            .find(|g| g.members.last() == Some(&last_idx))
        && group_needs_after(rows, &group.members)
    {
        group.after = collect_adjacent_after(adjacent_after, key);
    }

    (groups, attempt_groups)
}

/// Selects at most `max_items` page rows and bounded edge lookaround from the pinned SQLite WAL
/// snapshot (after `state.read()` is already released), in ONE scan over `entities WHERE kind = 'transcript'`
/// using zero-allocation header peeking + bounded heaps, plus O(log N) PK point lookups for
/// `harness::transcript` attempt continuations.
fn select_transcript_window_sql(
    sql: &rusqlite::Connection,
    thread_id: &str,
    bounds: &v1::TranscriptReadBounds,
) -> Result<TranscriptWindow, DaemonError> {
    select_transcript_window_sql_with_stats(sql, thread_id, bounds).map(|(window, _)| window)
}

/// Tracks the top-2 distinct `RowClass`es with the largest `(ordinal, idx)` keys among empty
/// `Body::Text` rows preceding the page. By pigeonhole, for any anchor `RowClass`, at least one
/// slot gives the exact highest-key foreign empty-row barrier in strict O(1) memory (`F314`/`F438`).
#[derive(Default)]
struct EmptyBarrierMax {
    slots: [Option<(RowClass, (u64, usize))>; 2],
}

impl EmptyBarrierMax {
    fn might_improve(&self, key: (u64, usize)) -> bool {
        self.slots[1].as_ref().is_none_or(|(_, k)| key > *k)
    }

    fn record(&mut self, class: RowClass, key: (u64, usize)) {
        for slot in &mut self.slots {
            if let Some((c, k)) = slot
                && *c == class
            {
                if key > *k {
                    *k = key;
                }
                self.sort_desc();
                return;
            }
        }
        if self.slots[1].as_ref().is_none_or(|(_, k)| key > *k) {
            self.slots[1] = Some((class, key));
            self.sort_desc();
        }
    }

    fn sort_desc(&mut self) {
        if let (Some((_, k0)), Some((_, k1))) = (&self.slots[0], &self.slots[1]) {
            if k1 > k0 {
                self.slots.swap(0, 1);
            }
        } else if self.slots[0].is_none() && self.slots[1].is_some() {
            self.slots.swap(0, 1);
        }
    }

    fn barrier_for(&self, anchor: &RowClass) -> Option<(u64, usize)> {
        self.slots
            .iter()
            .flatten()
            .find(|(class, _)| class != anchor)
            .map(|(_, key)| *key)
    }
}

/// Mirror of [`EmptyBarrierMax`] tracking the bottom-2 distinct `RowClass`es with the smallest
/// keys among empty `Body::Text` rows following the page.
#[derive(Default)]
struct EmptyBarrierMin {
    slots: [Option<(RowClass, (u64, usize))>; 2],
}

impl EmptyBarrierMin {
    fn might_improve(&self, key: (u64, usize)) -> bool {
        self.slots[1].as_ref().is_none_or(|(_, k)| key < *k)
    }

    fn record(&mut self, class: RowClass, key: (u64, usize)) {
        for slot in &mut self.slots {
            if let Some((c, k)) = slot
                && *c == class
            {
                if key < *k {
                    *k = key;
                }
                self.sort_asc();
                return;
            }
        }
        if self.slots[1].as_ref().is_none_or(|(_, k)| key < *k) {
            self.slots[1] = Some((class, key));
            self.sort_asc();
        }
    }

    fn sort_asc(&mut self) {
        if let (Some((_, k0)), Some((_, k1))) = (&self.slots[0], &self.slots[1]) {
            if k1 < k0 {
                self.slots.swap(0, 1);
            }
        } else if self.slots[0].is_none() && self.slots[1].is_some() {
            self.slots.swap(0, 1);
        }
    }

    fn barrier_for(&self, anchor: &RowClass) -> Option<(u64, usize)> {
        self.slots
            .iter()
            .flatten()
            .find(|(class, _)| class != anchor)
            .map(|(_, key)| *key)
    }
}

fn select_transcript_window_sql_with_stats(
    sql: &rusqlite::Connection,
    thread_id: &str,
    bounds: &v1::TranscriptReadBounds,
) -> Result<(TranscriptWindow, SelectStats), DaemonError> {
    let max_items = bounds.max_items.unwrap_or(MAX_TRANSCRIPT_READ_ITEMS) as usize;
    let mut stats = SelectStats::default();
    let mut newest: Option<u64> = None;

    let mut page_blobs: Vec<KeyedBlob>;
    let mut before_heap: BinaryHeap<Reverse<KeyedBlob>> = BinaryHeap::new();
    let mut after_heap: BinaryHeap<KeyedBlob> = BinaryHeap::new();
    let mut before_empty = EmptyBarrierMax::default();
    let mut after_empty = EmptyBarrierMin::default();
    let mut tail_after_blobs: Option<Vec<KeyedBlob>> = None;

    let record_before_empty = |tracker: &mut EmptyBarrierMax,
                               key: (u64, usize),
                               blob: &[u8]|
     -> Result<(), DaemonError> {
        if tracker.might_improve(key) {
            crate::transcript_work::decoded();
            let item = v1::TranscriptItem::decode(blob)?;
            tracker.record(classify_row(&item), key);
        }
        Ok(())
    };
    let record_after_empty = |tracker: &mut EmptyBarrierMin,
                              key: (u64, usize),
                              blob: &[u8]|
     -> Result<(), DaemonError> {
        if tracker.might_improve(key) {
            crate::transcript_work::decoded();
            let item = v1::TranscriptItem::decode(blob)?;
            tracker.record(classify_row(&item), key);
        }
        Ok(())
    };

    let mut stmt = sql.prepare_cached(
        "SELECT id, body FROM entities WHERE kind = 'transcript' ORDER BY id ASC",
    )?;
    stmt.reset_status(rusqlite::StatementStatus::VmStep);

    match bounds.start {
        Some(Start::Tail(tail)) => {
            let tail_len = tail as usize;
            let mut tail_heap: BinaryHeap<Reverse<KeyedBlob>> = BinaryHeap::with_capacity(tail_len);
            let mut rows = stmt.query([])?;
            let mut idx = 0usize;
            while let Some(row) = rows.next()? {
                stats.entities_visited += 1;
                crate::transcript_work::visited();
                let cur_idx = idx;
                idx += 1;
                let blob = row.get_ref(1)?.as_bytes().map_err(|_| {
                    DaemonError::Invalid("transcript entity body must be BLOB".into())
                })?;
                let Some((row_thread, ordinal, empty_text)) = peek_transcript_header(blob) else {
                    continue;
                };
                if row_thread != thread_id {
                    continue;
                }
                newest = Some(newest.map_or(ordinal, |n| n.max(ordinal)));
                let key = (ordinal, cur_idx);
                let enters_tail = tail_heap.len() < tail_len
                    || tail_heap.peek().is_some_and(|Reverse(top)| key > top.key);
                if enters_tail {
                    if let Some(evicted) = push_largest_evict(
                        &mut tail_heap,
                        tail_len,
                        KeyedBlob {
                            key,
                            blob: blob.to_vec(),
                        },
                    ) {
                        if peek_transcript_header(&evicted.blob).is_some_and(|(_, _, e)| e) {
                            record_before_empty(&mut before_empty, evicted.key, &evicted.blob)?;
                        } else {
                            push_largest_evict(&mut before_heap, MAX_AGENT_BEARER_LEN, evicted);
                        }
                    }
                } else if empty_text {
                    record_before_empty(&mut before_empty, key, blob)?;
                } else {
                    let enters_before = before_heap.len() < MAX_AGENT_BEARER_LEN
                        || before_heap.peek().is_some_and(|Reverse(top)| key > top.key);
                    if enters_before {
                        push_largest_evict(
                            &mut before_heap,
                            MAX_AGENT_BEARER_LEN,
                            KeyedBlob {
                                key,
                                blob: blob.to_vec(),
                            },
                        );
                    }
                }
            }
            let mut tail_items: Vec<KeyedBlob> =
                tail_heap.into_iter().map(|Reverse(k)| k).collect();
            tail_items.sort_unstable_by_key(|k| k.key);
            if tail_items.len() > max_items {
                tail_after_blobs = Some(tail_items.split_off(max_items));
            } else {
                tail_after_blobs = Some(Vec::new());
            }
            page_blobs = tail_items;
        }
        Some(Start::AfterOrdinal(after)) => {
            let mut page_heap: BinaryHeap<KeyedBlob> = BinaryHeap::with_capacity(max_items);
            let mut rows = stmt.query([])?;
            let mut idx = 0usize;
            while let Some(row) = rows.next()? {
                stats.entities_visited += 1;
                crate::transcript_work::visited();
                let cur_idx = idx;
                idx += 1;
                let blob = row.get_ref(1)?.as_bytes().map_err(|_| {
                    DaemonError::Invalid("transcript entity body must be BLOB".into())
                })?;
                let Some((row_thread, ordinal, empty_text)) = peek_transcript_header(blob) else {
                    continue;
                };
                if row_thread != thread_id {
                    continue;
                }
                newest = Some(newest.map_or(ordinal, |n| n.max(ordinal)));
                let key = (ordinal, cur_idx);
                if ordinal <= after {
                    if empty_text {
                        record_before_empty(&mut before_empty, key, blob)?;
                    } else {
                        let enters_before = before_heap.len() < MAX_AGENT_BEARER_LEN
                            || before_heap.peek().is_some_and(|Reverse(top)| key > top.key);
                        if enters_before {
                            push_largest_evict(
                                &mut before_heap,
                                MAX_AGENT_BEARER_LEN,
                                KeyedBlob {
                                    key,
                                    blob: blob.to_vec(),
                                },
                            );
                        }
                    }
                    continue;
                }
                let enters_page = page_heap.len() < max_items
                    || page_heap.peek().is_some_and(|top| key < top.key);
                if enters_page {
                    if let Some(evicted) = push_smallest_evict(
                        &mut page_heap,
                        max_items,
                        KeyedBlob {
                            key,
                            blob: blob.to_vec(),
                        },
                    ) {
                        if peek_transcript_header(&evicted.blob).is_some_and(|(_, _, e)| e) {
                            record_after_empty(&mut after_empty, evicted.key, &evicted.blob)?;
                        } else {
                            push_smallest_evict(&mut after_heap, MAX_AGENT_BEARER_LEN, evicted);
                        }
                    }
                } else if empty_text {
                    record_after_empty(&mut after_empty, key, blob)?;
                } else {
                    let enters_after = after_heap.len() < MAX_AGENT_BEARER_LEN
                        || after_heap.peek().is_some_and(|top| key < top.key);
                    if enters_after {
                        push_smallest_evict(
                            &mut after_heap,
                            MAX_AGENT_BEARER_LEN,
                            KeyedBlob {
                                key,
                                blob: blob.to_vec(),
                            },
                        );
                    }
                }
            }
            page_blobs = page_heap.into_vec();
            page_blobs.sort_unstable_by_key(|k| k.key);
        }
        None => {
            let mut page_heap: BinaryHeap<KeyedBlob> = BinaryHeap::with_capacity(max_items);
            let mut rows = stmt.query([])?;
            let mut idx = 0usize;
            while let Some(row) = rows.next()? {
                stats.entities_visited += 1;
                crate::transcript_work::visited();
                let cur_idx = idx;
                idx += 1;
                let blob = row.get_ref(1)?.as_bytes().map_err(|_| {
                    DaemonError::Invalid("transcript entity body must be BLOB".into())
                })?;
                let Some((row_thread, ordinal, empty_text)) = peek_transcript_header(blob) else {
                    continue;
                };
                if row_thread != thread_id {
                    continue;
                }
                newest = Some(newest.map_or(ordinal, |n| n.max(ordinal)));
                let key = (ordinal, cur_idx);
                let enters_page = page_heap.len() < max_items
                    || page_heap.peek().is_some_and(|top| key < top.key);
                if enters_page {
                    if let Some(evicted) = push_smallest_evict(
                        &mut page_heap,
                        max_items,
                        KeyedBlob {
                            key,
                            blob: blob.to_vec(),
                        },
                    ) {
                        if peek_transcript_header(&evicted.blob).is_some_and(|(_, _, e)| e) {
                            record_after_empty(&mut after_empty, evicted.key, &evicted.blob)?;
                        } else {
                            push_smallest_evict(&mut after_heap, MAX_AGENT_BEARER_LEN, evicted);
                        }
                    }
                } else if empty_text {
                    record_after_empty(&mut after_empty, key, blob)?;
                } else {
                    let enters_after = after_heap.len() < MAX_AGENT_BEARER_LEN
                        || after_heap.peek().is_some_and(|top| key < top.key);
                    if enters_after {
                        push_smallest_evict(
                            &mut after_heap,
                            MAX_AGENT_BEARER_LEN,
                            KeyedBlob {
                                key,
                                blob: blob.to_vec(),
                            },
                        );
                    }
                }
            }
            page_blobs = page_heap.into_vec();
            page_blobs.sort_unstable_by_key(|k| k.key);
        }
    }
    stats.scan_vm_steps = i64::from(stmt.get_status(rusqlite::StatementStatus::VmStep));
    drop(stmt);

    let decode_blob =
        |blob: &[u8], stats: &mut SelectStats| -> Result<v1::TranscriptItem, DaemonError> {
            stats.rows_decoded += 1;
            crate::transcript_work::decoded();
            Ok(v1::TranscriptItem::decode(blob)?)
        };

    let mut rows: Vec<v1::TranscriptItem> = Vec::with_capacity(page_blobs.len());
    for entry in &page_blobs {
        rows.push(decode_blob(&entry.blob, &mut stats)?);
    }
    if rows.is_empty() {
        return Ok((
            TranscriptWindow {
                thread_id: thread_id.to_owned(),
                rows: Vec::new(),
                groups: Vec::new(),
                newest,
            },
            stats,
        ));
    }

    // Only decode bounded adjacent lookaround rows when the leading/trailing row is an `Adjacent`
    // row (Attempt rows use O(log N) PK lookups and Independent rows need zero lookaround),
    // stopping at any foreign-speaker/turn/role empty-row barrier.
    let adjacent_before = if let Some(first) = rows.first()
        && let class @ RowClass::Adjacent(_) = classify_row(first)
    {
        let barrier = before_empty.barrier_for(&class);
        let mut blobs: Vec<KeyedBlob> = before_heap
            .into_iter()
            .map(|Reverse(k)| k)
            .filter(|k| barrier.is_none_or(|b| k.key > b))
            .collect();
        blobs.sort_unstable_by_key(|k| k.key);
        let mut decoded = Vec::with_capacity(blobs.len());
        for entry in &blobs {
            decoded.push(decode_blob(&entry.blob, &mut stats)?);
        }
        decoded
    } else {
        Vec::new()
    };

    let adjacent_after = if let Some(last) = rows.last()
        && let class @ RowClass::Adjacent(_) = classify_row(last)
    {
        let blobs: Vec<KeyedBlob> = match tail_after_blobs {
            Some(extra) => extra,
            None => {
                let barrier = after_empty.barrier_for(&class);
                let mut items: Vec<KeyedBlob> = after_heap
                    .into_iter()
                    .filter(|k| barrier.is_none_or(|b| k.key < b))
                    .collect();
                items.sort_unstable_by_key(|k| k.key);
                items
            }
        };
        let mut decoded = Vec::with_capacity(blobs.len());
        for entry in &blobs {
            decoded.push(decode_blob(&entry.blob, &mut stats)?);
        }
        decoded
    } else {
        Vec::new()
    };

    let (mut groups, attempt_groups) =
        build_redaction_groups(&rows, &adjacent_before, &adjacent_after);

    if !attempt_groups.is_empty() {
        let mut point_stmt =
            sql.prepare_cached("SELECT body FROM entities WHERE kind = 'transcript' AND id = ?1")?;
        for meta in attempt_groups {
            let group = &mut groups[meta.group_idx];
            if meta.first_seq > 1 && group_needs_before(&rows, &group.members) {
                group.before = lookup_attempt_before(
                    &mut point_stmt,
                    thread_id,
                    &meta.key,
                    meta.first_seq,
                    &mut stats,
                )?;
            }
            if group_needs_after(&rows, &group.members) {
                group.after = lookup_attempt_after(
                    &mut point_stmt,
                    thread_id,
                    &meta.key,
                    meta.last_seq,
                    &mut stats,
                )?;
            }
        }
    }

    Ok((
        TranscriptWindow {
            thread_id: thread_id.to_owned(),
            rows,
            groups,
            newest,
        },
        stats,
    ))
}

fn redact_window_groups(rows: &[v1::TranscriptItem], groups: &[RedactionGroup]) -> Vec<String> {
    let mut out = vec![String::new(); rows.len()];
    for group in groups {
        if group.members.len() == 1 && group.before.is_empty() && group.after.is_empty() {
            let idx = group.members[0];
            let text = body_text(&rows[idx]);
            out[idx] = if text.is_empty() {
                String::new()
            } else {
                redact_bearers(text).into_owned()
            };
            continue;
        }
        let capacity = group.before.len()
            + group.after.len()
            + group
                .members
                .iter()
                .map(|&idx| body_text(&rows[idx]).len())
                .sum::<usize>();
        let mut stream = String::with_capacity(capacity);
        stream.push_str(&group.before);
        let mut ranges = Vec::with_capacity(group.members.len());
        for &idx in &group.members {
            let at = stream.len();
            stream.push_str(body_text(&rows[idx]));
            ranges.push(at..stream.len());
        }
        stream.push_str(&group.after);
        let redacted = redact_stream_ranges(&stream, &ranges);
        for (&idx, text) in group.members.iter().zip(redacted) {
            out[idx] = text;
        }
    }
    out
}

fn apply_redaction_to_item(item: &v1::TranscriptItem, redacted_text: &str) -> v1::TranscriptItem {
    let mut out = item.clone();
    out.turn_id = redact_bearers(&item.turn_id).into_owned();
    out.wave_id = redact_bearers(&item.wave_id).into_owned();
    for att in &mut out.attachments {
        att.name = redact_bearers(&att.name).into_owned();
    }
    if let Some(body) = out.body.as_mut() {
        match body {
            Body::Text(text) => {
                text.author_id = redact_bearers(&text.author_id).into_owned();
                if let Some(label) = text.author_label.as_mut() {
                    *label = redact_bearers(label).into_owned();
                }
                text.text = redacted_text.to_owned();
            }
            Body::Tool(tool) => {
                tool.tool_key = redact_bearers(&tool.tool_key).into_owned();
                tool.summary = redacted_text.to_owned();
            }
            Body::Spawn(spawn) => {
                spawn.child_agent_id = redact_bearers(&spawn.child_agent_id).into_owned();
                spawn.role_key = redact_bearers(&spawn.role_key).into_owned();
                spawn.title = redacted_text.to_owned();
            }
            Body::Approval(approval) => {
                approval.request_id = redact_bearers(&approval.request_id).into_owned();
                approval.summary = redacted_text.to_owned();
            }
            Body::Marker(marker) => {
                marker.marker_id = redact_bearers(&marker.marker_id).into_owned();
                marker.label = redacted_text.to_owned();
            }
            Body::Evidence(evidence) => {
                evidence.id = redact_bearers(&evidence.id).into_owned();
            }
            Body::Handoff(handoff) => {
                handoff.from_account_key = redact_bearers(&handoff.from_account_key).into_owned();
                handoff.to_account_key = redact_bearers(&handoff.to_account_key).into_owned();
            }
        }
    }
    out
}

fn sync_shrunk_value_into_item(item: &mut v1::TranscriptItem, rendered: &Value) {
    let str_field = |key: &str| rendered.get(key).and_then(Value::as_str);
    if let Some(turn_id) = str_field("turn_id") {
        item.turn_id = turn_id.to_owned();
    }
    if let Some(body) = item.body.as_mut() {
        match body {
            Body::Text(text) => {
                if let Some(v) = str_field("author_id") {
                    text.author_id = v.to_owned();
                }
                if let Some(v) = str_field("text") {
                    text.text = v.to_owned();
                }
            }
            Body::Tool(tool) => {
                if let Some(v) = str_field("tool_key") {
                    tool.tool_key = v.to_owned();
                }
                if let Some(v) = str_field("text") {
                    tool.summary = v.to_owned();
                }
            }
            Body::Spawn(spawn) => {
                if let Some(v) = str_field("child_agent_id") {
                    spawn.child_agent_id = v.to_owned();
                }
                if let Some(v) = str_field("role_key") {
                    spawn.role_key = v.to_owned();
                }
                if let Some(v) = str_field("text") {
                    spawn.title = v.to_owned();
                }
            }
            Body::Approval(approval) => {
                if let Some(v) = str_field("request_id") {
                    approval.request_id = v.to_owned();
                }
                if let Some(v) = str_field("text") {
                    approval.summary = v.to_owned();
                }
            }
            Body::Marker(marker) => {
                if let Some(v) = str_field("marker_id") {
                    marker.marker_id = v.to_owned();
                }
                if let Some(v) = str_field("text") {
                    marker.label = v.to_owned();
                }
            }
            Body::Evidence(evidence) => {
                if let Some(v) = str_field("ref_id") {
                    evidence.id = v.to_owned();
                }
            }
            Body::Handoff(handoff) => {
                if let Some(v) = str_field("from_account_key") {
                    handoff.from_account_key = v.to_owned();
                }
                if let Some(v) = str_field("to_account_key") {
                    handoff.to_account_key = v.to_owned();
                }
            }
        }
    }
}

fn render_transcript_page(
    window: &TranscriptWindow,
    bounds: &v1::TranscriptReadBounds,
    cut: ReadCut,
) -> Result<BoundedTranscriptPage, Status> {
    let max_tokens = bounds.max_tokens.unwrap_or(MAX_TRANSCRIPT_READ_TOKENS) as usize;
    let fits =
        |items: &[Value]| page_tokens_for(&window.thread_id, items, window.newest) <= max_tokens;
    let texts = redact_window_groups(&window.rows, &window.groups);
    let mut json_items: Vec<Value> = Vec::with_capacity(window.rows.len());
    let mut typed_items: Vec<v1::TranscriptItem> = Vec::with_capacity(window.rows.len());
    for (row, text) in window.rows.iter().zip(texts) {
        let mut typed = apply_redaction_to_item(row, &text);
        let rendered = render_item(&typed, text);
        json_items.push(rendered);
        if fits(&json_items) {
            typed_items.push(typed);
            continue;
        }
        let mut rendered = json_items.pop().expect("just pushed");
        if !json_items.is_empty() {
            break;
        }
        shrink_to_budget(&mut rendered, |item| fits(std::slice::from_ref(item)));
        if !fits(std::slice::from_ref(&rendered)) {
            return Err(Status::invalid_argument(
                "max_tokens is too small for one item of this thread",
            ));
        }
        sync_shrunk_value_into_item(&mut typed, &rendered);
        json_items.push(rendered);
        typed_items.push(typed);
        break;
    }
    let next_after_ordinal = page_next_after(&json_items, window.newest);
    let mcp_payload = page_value(&window.thread_id, json_items, window.newest);
    Ok(BoundedTranscriptPage {
        thread_id: window.thread_id.clone(),
        rows: typed_items,
        mcp_payload,
        next_after_ordinal,
        at: cut.cursor(),
    })
}

fn page_next_after(items: &[Value], newest: Option<u64>) -> Option<u64> {
    let last = items.last().and_then(|item| item["ordinal"].as_u64());
    let more = last.zip(newest).is_some_and(|(last, newest)| newest > last);
    last.filter(|_| more)
}

/// The exact transcript payload JSON the MCP action serves; `next_after_ordinal` is set while rows
/// newer than the page remain.
///
/// All fields emitted here (`items`, `next_after_ordinal`, `thread_id`) and every field on each
/// element of `items` count toward `max_tokens`. Outer MCP gateway fields (`next_step`, spill
/// metadata, `CallToolResult` / JSON-RPC envelope) are added after sizing.
fn page_value(thread_id: &str, items: Vec<Value>, newest: Option<u64>) -> Value {
    let next = page_next_after(&items, newest);
    json!({
        "thread_id": thread_id,
        "items": items,
        "next_after_ordinal": next,
    })
}

/// Borrowed mirror of [`page_value`] with identical alphabetical key order so budget checks avoid
/// cloning `items` while matching the serialized MCP payload JSON byte-for-byte.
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

/// The longest agent or bridge bearer the daemon mints: the longer prefix, hyphenated UUIDv7 token id, `:`, hex secret.
pub const MAX_AGENT_BEARER_LEN: usize =
    max_prefix_len(super::AGENT_TOKEN_PREFIX, super::BRIDGE_TOKEN_PREFIX)
        + uuid::fmt::Hyphenated::LENGTH
        + 1
        + 2 * <<sha2::Sha256 as sha2::digest::OutputSizeUser>::OutputSize as sha2::digest::typenum::Unsigned>::USIZE;

const fn max_prefix_len(a: &str, b: &str) -> usize {
    if a.len() > b.len() { a.len() } else { b.len() }
}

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

/// The redacted text of each row in `page`, using provenance grouping so resumed attempt output
/// segments remain linked across intervening non-attempt events while independent rows (system
/// notices, owner messages, tools, markers, evidence, other turns/authors) never cross-redact.
#[cfg(test)]
fn redacted_texts(thread: &[&v1::TranscriptItem], page: Range<usize>) -> Vec<String> {
    if page.is_empty() {
        return Vec::new();
    }
    let page_owned: Vec<v1::TranscriptItem> = thread[page.clone()]
        .iter()
        .map(|item| (*item).clone())
        .collect();
    let before_owned: Vec<v1::TranscriptItem> = thread[..page.start]
        .iter()
        .map(|item| (*item).clone())
        .collect();
    let after_owned: Vec<v1::TranscriptItem> = thread[page.end..]
        .iter()
        .map(|item| (*item).clone())
        .collect();
    let (mut groups, attempt_groups) =
        build_redaction_groups(&page_owned, &before_owned, &after_owned);
    for meta in attempt_groups {
        let group = &mut groups[meta.group_idx];
        if meta.first_seq > 1 && group_needs_before(&page_owned, &group.members) {
            let mut pieces: Vec<&str> = Vec::new();
            let mut need = MAX_AGENT_BEARER_LEN;
            let mut expected = meta.first_seq - 1;
            for row in thread[..page.start].iter().rev() {
                let id = ref_id(&row.r#ref);
                if let Some((attempt, seq)) = parse_attempt_ref(&id)
                    && attempt == meta.key.attempt_key
                {
                    if seq != expected {
                        break;
                    }
                    match classify_row(row) {
                        RowClass::Attempt {
                            key: ref found_key,
                            seq: found_seq,
                        } if found_key == &meta.key && found_seq == seq => {}
                        _ => break,
                    }
                    let text = body_text(row);
                    if !text.is_empty() {
                        let taken =
                            &text[text.ceil_char_boundary(text.len().saturating_sub(need))..];
                        if taken.is_empty() {
                            break;
                        }
                        pieces.push(taken);
                        need -= taken.len();
                        if need == 0
                            || taken.contains(|c| !is_bearer_char(c))
                            || taken.len() < text.len()
                        {
                            break;
                        }
                    }
                    if expected <= 1 {
                        break;
                    }
                    expected -= 1;
                }
            }
            group.before = pieces.into_iter().rev().collect();
        }
        if group_needs_after(&page_owned, &group.members) {
            let mut out = String::new();
            let mut need = MAX_AGENT_BEARER_LEN;
            let mut expected = meta.last_seq + 1;
            for row in &thread[page.end..] {
                let id = ref_id(&row.r#ref);
                if let Some((attempt, seq)) = parse_attempt_ref(&id)
                    && attempt == meta.key.attempt_key
                {
                    if seq != expected {
                        break;
                    }
                    match classify_row(row) {
                        RowClass::Attempt {
                            key: ref found_key,
                            seq: found_seq,
                        } if found_key == &meta.key && found_seq == seq => {}
                        _ => break,
                    }
                    let text = body_text(row);
                    if !text.is_empty() {
                        let taken = &text[..text.floor_char_boundary(need)];
                        if taken.is_empty() {
                            break;
                        }
                        out.push_str(taken);
                        need -= taken.len();
                        if need == 0
                            || taken.contains(|c| !is_bearer_char(c))
                            || taken.len() < text.len()
                        {
                            break;
                        }
                    }
                    expected += 1;
                }
            }
            group.after = out;
        }
    }
    redact_window_groups(&page_owned, &groups)
}

/// Test helper exposing the bounded lookaround stream for consecutive adjacent text rows.
#[cfg(test)]
fn bearer_stream(
    thread: &[&v1::TranscriptItem],
    page: Range<usize>,
) -> (String, Vec<Range<usize>>) {
    if page.is_empty() {
        return (String::new(), Vec::new());
    }
    let before_owned: Vec<v1::TranscriptItem> = thread[..page.start]
        .iter()
        .map(|item| (*item).clone())
        .collect();
    let after_owned: Vec<v1::TranscriptItem> = thread[page.end..]
        .iter()
        .map(|item| (*item).clone())
        .collect();
    let before = match classify_row(thread[page.start]) {
        RowClass::Adjacent(ref key) => collect_adjacent_before(&before_owned, key),
        _ => String::new(),
    };
    let after = match classify_row(thread[page.end - 1]) {
        RowClass::Adjacent(ref key) => collect_adjacent_after(&after_owned, key),
        _ => String::new(),
    };
    let mut stream = before;
    let slice = &thread[page];
    let mut rows = Vec::with_capacity(slice.len());
    for (idx, row) in slice.iter().enumerate() {
        if idx > 0 {
            let same = matches!(
                (classify_row(slice[idx - 1]), classify_row(row)),
                (RowClass::Adjacent(a), RowClass::Adjacent(b)) if a == b
            );
            if !same {
                stream.push('\0');
            }
        }
        let at = stream.len();
        stream.push_str(body_text(row));
        rows.push(at..stream.len());
    }
    stream.push_str(&after);
    (stream, rows)
}

/// The free-text body of a row.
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

/// The smallest `max_tokens` a transcript page accepts: a page of one fully shrunk item of a minted
/// (`thread-<agent id>`) thread fits it, counting the transcript payload envelope and rendered item
/// fields (see [`read_transcript_page`]).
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
    Ok(conn
        .query_row(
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

pub(crate) fn read_cut_from_sql(sql: &rusqlite::Connection) -> Result<ReadCut, DaemonError> {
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

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

#[derive(Debug, Default)]
struct GrantQueryStats {
    rows_fetched: usize,
    vm_steps: i64,
}

/// Lists `thread_read_grants` rows using SQLite keyset pagination (`LIMIT page_size + 1`):
/// - Owner (and paired owner devices) see all grants.
/// - Agents see only grants naming their `agent_id` (`grantee_kind = 'agent'`) or `principal`
///   (`grantee_kind = 'principal'`).
/// - Normalizes `window.target.thread_id` and `window.target.entity_id` into one thread selector
///   (rejecting conflicting values) while keeping the caller's grantee filter intact.
pub fn list_thread_read_grants(
    sql: &rusqlite::Connection,
    actor: &crate::daemon::Actor,
    request: &akort_proto::v1::ListThreadReadGrantsRequest,
) -> Result<akort_proto::v1::ListThreadReadGrantsResponse, crate::error::DaemonError> {
    list_thread_read_grants_with_stats(sql, actor, request).map(|(response, _)| response)
}

/// Single normalization of `window.target.thread_id` / `entity_id` into one thread selector.
pub(crate) fn normalize_grant_thread_selector(
    request: &akort_proto::v1::ListThreadReadGrantsRequest,
) -> Result<Option<&str>, DaemonError> {
    let target = request.window.as_ref().and_then(|w| w.target.as_ref());
    match (
        target
            .and_then(|t| t.thread_id.as_deref())
            .filter(|id| !id.is_empty()),
        target
            .and_then(|t| t.entity_id.as_deref())
            .filter(|id| !id.is_empty()),
    ) {
        (Some(tid), Some(eid)) if tid != eid => Err(DaemonError::Invalid(
            "window.target.thread_id and window.target.entity_id disagree".into(),
        )),
        (Some(tid), _) | (None, Some(tid)) => Ok(Some(tid)),
        (None, None) => Ok(None),
    }
}

fn list_thread_read_grants_with_stats(
    sql: &rusqlite::Connection,
    actor: &crate::daemon::Actor,
    request: &akort_proto::v1::ListThreadReadGrantsRequest,
) -> Result<
    (
        akort_proto::v1::ListThreadReadGrantsResponse,
        GrantQueryStats,
    ),
    DaemonError,
> {
    let cut = read_cut_from_sql(sql)?;
    let window = request.window.as_ref();
    cut.check_window(window)
        .map_err(paging_status_to_daemon_error)?;

    let direction = window
        .and_then(|w| w.direction)
        .map(|raw| {
            v1::Direction::try_from(raw)
                .map_err(|_| DaemonError::Invalid("window.direction is unknown".into()))
        })
        .transpose()?;
    let backward = match direction {
        None | Some(v1::Direction::Forward) => false,
        Some(v1::Direction::Backward) => true,
        Some(v1::Direction::Around) => {
            return Err(DaemonError::Unsupported(
                "DIRECTION_AROUND windows are not served yet; page forward from the anchor".into(),
            ));
        }
    };

    let target = window.and_then(|w| w.target.as_ref());
    let target_thread = normalize_grant_thread_selector(request)?;
    let target_mission = target
        .and_then(|t| t.mission_id.as_deref())
        .filter(|id| !id.is_empty());

    let (agent_id, principal, scope_actor) = match &actor.kind {
        ActorKind::Owner | ActorKind::Device => (None, None, "owner".to_owned()),
        ActorKind::Agent { agent_id, .. } => (
            Some(agent_id.as_str()),
            Some(actor.principal.as_str()),
            format!("agent:{agent_id}:{}", actor.principal),
        ),
        ActorKind::Bridge { .. } => {
            return Err(DaemonError::Rejected(issue(IssueCode::PermissionDenied)));
        }
    };

    let filter = window.map(|w| w.filter.as_str()).unwrap_or_default();
    let anchor = window
        .and_then(|w| w.anchor_id.as_deref())
        .unwrap_or_default();
    let scope = format!(
        "thread_read_grants:{scope_actor}:{}:{}",
        target_thread.unwrap_or(""),
        target_mission.unwrap_or(""),
    );
    let scope_hash = fnv64(&[
        cut.env.as_bytes(),
        scope.as_bytes(),
        filter.as_bytes(),
        anchor.as_bytes(),
        &[u8::from(backward)],
    ]);

    let page_req = window.and_then(|w| w.page.as_ref());
    let size = page_req
        .map(|p| p.page_size as usize)
        .filter(|size| *size > 0)
        .unwrap_or(DEFAULT_PAGE_SIZE)
        .min(MAX_PAGE_SIZE);
    let token = page_req.map(|p| p.page_token.as_str()).unwrap_or_default();
    let after: Option<String> = if token.is_empty() {
        None
    } else {
        let mut parts = token.splitn(3, '.');
        let (Some(hash), Some(watermark), Some(last_hex)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Err(DaemonError::Invalid("malformed page_token".into()));
        };
        if hash != format!("{scope_hash:016x}") {
            return Err(DaemonError::Invalid(
                "page_token belongs to another query".into(),
            ));
        }
        let watermark: u64 = watermark
            .parse()
            .map_err(|_| DaemonError::Invalid("malformed page_token".into()))?;
        if watermark > cut.head {
            return Err(DaemonError::Invalid("page_token is from the future".into()));
        }
        let last = hex_decode(last_hex)
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or_else(|| DaemonError::Invalid("malformed page_token".into()))?;
        Some(last)
    };

    let filter_param = (!filter.is_empty()).then_some(filter);
    let (keyset_bound, sql_text) = match (backward, after.as_deref(), !anchor.is_empty()) {
        (false, Some(last), _) => (
            Some(last),
            "SELECT grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id,
                    target_mission_id, created_at_ms, revoked_at_ms, revoked_by
             FROM thread_read_grants
             WHERE (?1 IS NULL
                    OR (grantee_kind = 'agent' AND grantee_id = ?1)
                    OR (grantee_kind = 'principal' AND grantee_id = ?2))
               AND (?3 IS NULL OR target_thread_id = ?3)
               AND (?4 IS NULL OR target_mission_id = ?4)
               AND (?5 IS NULL OR instr(grant_id, ?5) > 0)
               AND grant_id > ?6
             ORDER BY grant_id ASC
             LIMIT ?7",
        ),
        (false, None, true) => (
            Some(anchor),
            "SELECT grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id,
                    target_mission_id, created_at_ms, revoked_at_ms, revoked_by
             FROM thread_read_grants
             WHERE (?1 IS NULL
                    OR (grantee_kind = 'agent' AND grantee_id = ?1)
                    OR (grantee_kind = 'principal' AND grantee_id = ?2))
               AND (?3 IS NULL OR target_thread_id = ?3)
               AND (?4 IS NULL OR target_mission_id = ?4)
               AND (?5 IS NULL OR instr(grant_id, ?5) > 0)
               AND grant_id >= ?6
             ORDER BY grant_id ASC
             LIMIT ?7",
        ),
        (false, None, false) => (
            None,
            "SELECT grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id,
                    target_mission_id, created_at_ms, revoked_at_ms, revoked_by
             FROM thread_read_grants
             WHERE (?1 IS NULL
                    OR (grantee_kind = 'agent' AND grantee_id = ?1)
                    OR (grantee_kind = 'principal' AND grantee_id = ?2))
               AND (?3 IS NULL OR target_thread_id = ?3)
               AND (?4 IS NULL OR target_mission_id = ?4)
               AND (?5 IS NULL OR instr(grant_id, ?5) > 0)
               AND (?6 IS NULL OR grant_id >= ?6)
             ORDER BY grant_id ASC
             LIMIT ?7",
        ),
        (true, Some(last), _) => (
            Some(last),
            "SELECT grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id,
                    target_mission_id, created_at_ms, revoked_at_ms, revoked_by
             FROM thread_read_grants
             WHERE (?1 IS NULL
                    OR (grantee_kind = 'agent' AND grantee_id = ?1)
                    OR (grantee_kind = 'principal' AND grantee_id = ?2))
               AND (?3 IS NULL OR target_thread_id = ?3)
               AND (?4 IS NULL OR target_mission_id = ?4)
               AND (?5 IS NULL OR instr(grant_id, ?5) > 0)
               AND grant_id < ?6
             ORDER BY grant_id DESC
             LIMIT ?7",
        ),
        (true, None, true) => (
            Some(anchor),
            "SELECT grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id,
                    target_mission_id, created_at_ms, revoked_at_ms, revoked_by
             FROM thread_read_grants
             WHERE (?1 IS NULL
                    OR (grantee_kind = 'agent' AND grantee_id = ?1)
                    OR (grantee_kind = 'principal' AND grantee_id = ?2))
               AND (?3 IS NULL OR target_thread_id = ?3)
               AND (?4 IS NULL OR target_mission_id = ?4)
               AND (?5 IS NULL OR instr(grant_id, ?5) > 0)
               AND grant_id <= ?6
             ORDER BY grant_id DESC
             LIMIT ?7",
        ),
        (true, None, false) => (
            None,
            "SELECT grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id,
                    target_mission_id, created_at_ms, revoked_at_ms, revoked_by
             FROM thread_read_grants
             WHERE (?1 IS NULL
                    OR (grantee_kind = 'agent' AND grantee_id = ?1)
                    OR (grantee_kind = 'principal' AND grantee_id = ?2))
               AND (?3 IS NULL OR target_thread_id = ?3)
               AND (?4 IS NULL OR target_mission_id = ?4)
               AND (?5 IS NULL OR instr(grant_id, ?5) > 0)
               AND (?6 IS NULL OR grant_id <= ?6)
             ORDER BY grant_id DESC
             LIMIT ?7",
        ),
    };

    let limit = (size + 1) as i64;
    let mut stmt = sql.prepare_cached(sql_text)?;
    stmt.reset_status(rusqlite::StatementStatus::VmStep);
    let mut rows_cursor = stmt.query(rusqlite::params![
        agent_id,
        principal,
        target_thread,
        target_mission,
        filter_param,
        keyset_bound,
        limit,
    ])?;

    let mut out: Vec<v1::ThreadReadGrant> = Vec::with_capacity(size.min(64));
    let mut bytes = 0usize;
    let mut last_key: Option<String> = None;
    let mut has_more = false;
    let mut stats = GrantQueryStats::default();

    while let Some(row) = rows_cursor.next()? {
        stats.rows_fetched += 1;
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
        let grant = v1::ThreadReadGrant {
            r#ref: Some(v1::Ref {
                kind: GRANT_REF_KIND.to_owned(),
                id: grant_id.clone(),
                revision,
                environment_id: cut.env.clone(),
            }),
            thread_id,
            grantee_id,
            granted_by,
            created_at: Some(ts_from_ms(created_at_ms)),
            revoked_at: revoked_at_ms.map(ts_from_ms),
            grantee_kind: Some(grantee_kind),
            mission_id,
            revoked_by,
        };
        if out.len() == size {
            has_more = true;
            break;
        }
        let len = grant.encoded_len();
        if len > MAX_PAGE_BYTES {
            if out.is_empty() {
                return Err(DaemonError::Invalid(format!(
                    "row exceeds page byte budget ({len} > {MAX_PAGE_BYTES} bytes)"
                )));
            }
            has_more = true;
            break;
        }
        if bytes + len > MAX_PAGE_BYTES {
            has_more = true;
            break;
        }
        bytes += len;
        out.push(grant);
        last_key = Some(grant_id);
    }
    drop(rows_cursor);
    stats.vm_steps = i64::from(stmt.get_status(rusqlite::StatementStatus::VmStep));

    let next_page_token = match (has_more, last_key) {
        (true, Some(last)) => {
            format!(
                "{scope_hash:016x}.{}.{}",
                cut.head,
                hex_encode(last.as_bytes())
            )
        }
        _ => String::new(),
    };
    let total_count_hint =
        (!has_more && after.is_none() && anchor.is_empty()).then_some(out.len() as u64);

    Ok((
        v1::ListThreadReadGrantsResponse {
            rows: out,
            page: Some(v1::PageInfo {
                next_page_token,
                has_more,
                total_count_hint,
            }),
            at: Some(cut.cursor()),
        },
        stats,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::pool::TurnAttempt;
    use crate::harness::transcript::{Cursor as TranscriptCursor, Output, write_in_tx};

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

    fn insert_entity(sql: &rusqlite::Connection, item: &v1::TranscriptItem) {
        let id = ref_id(&item.r#ref);
        let bytes = item.encode_to_vec();
        sql.execute(
            "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('transcript', ?1, ?2, 1)",
            rusqlite::params![id, bytes],
        )
        .expect("insert transcript entity");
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
        assert!(bearer.len() < MAX_AGENT_BEARER_LEN);
        let bridge = format!(
            "{}{}:{}",
            super::super::BRIDGE_TOKEN_PREFIX,
            uuid::Uuid::now_v7(),
            "cd".repeat(32)
        );
        assert!(crate::authz::parse_bridge_bearer(&bridge).is_some());
        assert_eq!(bridge.len(), MAX_AGENT_BEARER_LEN);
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
    fn read_transcript_masks_a_bridge_bearer_straddling_a_chunk_boundary() {
        let secret = format!(
            "{}{}:{}",
            super::super::BRIDGE_TOKEN_PREFIX,
            "0198b1c0-0000-7000-8000-000000000000",
            "ab".repeat(32)
        );
        assert_eq!(secret.len(), MAX_AGENT_BEARER_LEN);
        let (head, tail) = secret.split_at(secret.len() / 2);
        let run = 1 << 16;
        let items = text_rows(&[
            format!("{} {head}", "z".repeat(run)),
            format!("{tail} {}", "q".repeat(run)),
        ]);
        let thread: Vec<&v1::TranscriptItem> = items.iter().collect();
        for page in [0..1, 1..2, 0..2] {
            let texts = redacted_texts(&thread, page.clone());
            assert!(
                texts
                    .iter()
                    .all(|text| !text.contains("abab") && !text.contains("akort-bridge")),
                "{page:?}: leaked {texts:?}"
            );
        }
        let whole = redacted_texts(&thread, 0..2);
        assert_eq!(
            whole,
            [
                format!("{} [redacted]", "z".repeat(run)),
                format!("[redacted] {}", "q".repeat(run)),
            ]
        );
        let (stream, rows) = bearer_stream(&thread, 0..2);
        let redacted = redact_stream_ranges(&stream, &rows);
        assert!(
            redacted
                .iter()
                .all(|text| !text.contains("abab") && !text.contains("akort-bridge")),
            "{redacted:?}"
        );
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
        let agent_role = Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32);
        let coord_role = Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32);
        let sys_role = Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32);
        let owner_role = Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32);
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
            text_item("t1", "a1", agent_role, "akort-agent:tok-1:abcd"),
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
            text_item("t1", "a1", agent_role, "akort-agent:tok-2:ef01"),
            v1::TranscriptItem {
                turn_id: "t1".to_owned(),
                body: Some(Body::Evidence(v1::Ref {
                    id: "ev-1".to_owned(),
                    ..Default::default()
                })),
                ..Default::default()
            },
            text_item("t1", "a1", agent_role, "after-evidence"),
            text_item("t1", "a1", agent_role, "akort-agent:tok-3:2345"),
            text_item("t2", "a1", agent_role, "different-turn"),
            text_item("t2", "a1", agent_role, "akort-agent:tok-4:6789"),
            text_item("t2", "a2", agent_role, "different-author"),
            text_item("t2", "a2", agent_role, "akort-agent:tok-5:aaaa"),
            text_item("t2", "a2", coord_role, "different-role"),
            // F438: consecutive system notices sharing (turn_id="", author="system", System)
            // must NEVER cross-redact each other.
            text_item("", "system", sys_role, "wake akort-agent:tok-sys:bbbb"),
            text_item("", "system", sys_role, "independent-system-notice"),
            // F438: consecutive owner messages must NEVER cross-redact each other.
            text_item("t3", "owner", owner_role, "prompt akort-agent:tok-own:cccc"),
            text_item("t3", "owner", owner_role, "independent-owner-prompt"),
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
        assert_eq!(whole[14], "wake [redacted]");
        assert_eq!(whole[15], "independent-system-notice");
        assert_eq!(whole[16], "prompt [redacted]");
        assert_eq!(whole[17], "independent-owner-prompt");

        for (idx, expected) in whole.iter().enumerate() {
            let single = redacted_texts(&thread, idx..idx + 1);
            assert_eq!(&single[0], expected, "row {idx} diverged on 1-row page");
        }
    }

    #[test]
    fn writer_backed_resumed_attempt_masks_split_bearer_across_intervening_events() {
        let mut state = DaemonState::default();
        state.tables.agents.insert(
            "agent-w".into(),
            v1::Agent {
                r#ref: Some(v1::Ref {
                    kind: "agents".into(),
                    id: "agent-w".into(),
                    revision: 1,
                    environment_id: "env".into(),
                }),
                thread_id: "thread-w".into(),
                title: "worker".into(),
                ..Default::default()
            },
        );
        let attempt = TurnAttempt {
            turn_id: "turn-w1".into(),
            intent_key: "att-resume-1".into(),
            turn_generation: 1,
        };
        crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let (cursor, _) = write_in_tx(
                tx,
                "agent-w",
                &attempt,
                TranscriptCursor::default(),
                &[Output::Text(
                    "export TOKEN=akort-agent:tok-split:012345".into(),
                )],
            )
            .expect("tick 1");
            // Intervening system wake notice between ticks closes the open segment.
            let sys_ordinal = tx
                .rows::<v1::TranscriptItem>()
                .values()
                .map(|r| r.ordinal)
                .max()
                .unwrap_or(0)
                + 1;
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "transcript-sys-wake-1", 1)),
                thread_id: "thread-w".into(),
                turn_id: String::new(),
                ordinal: sys_ordinal,
                body: Some(Body::Text(v1::TextSegment {
                    author_id: "system".into(),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32),
                    text: "status-check-ok".into(),
                    ..Default::default()
                })),
                ..Default::default()
            });
            // Tick 2 resumes the same output attempt
            // so `open.ordinal != latest` closes tick 1's segment and writes a new segment for the
            // bearer tail, then emits an Output::Tool and independent post-tool text.
            let (_cursor2, _) = write_in_tx(
                tx,
                "agent-w",
                &attempt,
                cursor,
                &[
                    Output::Text("6789abcdef after-half".into()),
                    Output::Tool {
                        key: "bash".into(),
                        summary: "tool-runs-clean".into(),
                    },
                    Output::Text("post-tool-intact".into()),
                ],
            )
            .expect("tick 2");
            let mut written: Vec<v1::TranscriptItem> = tx
                .rows::<v1::TranscriptItem>()
                .values()
                .filter(|r| r.thread_id == "thread-w")
                .cloned()
                .collect();
            written.sort_by_key(|r| r.ordinal);
            assert_eq!(
                written.len(),
                5,
                "tick1, sys, tick2-text, tick2-tool, tick2-post"
            );
            for item in &written {
                insert_entity(tx.sql, item);
            }
            // Full page via SQL selector.
            let (full_win, _) = select_transcript_window_sql_with_stats(
                tx.sql,
                "thread-w",
                &v1::TranscriptReadBounds::default(),
            )
            .expect("full");
            let full_texts = redact_window_groups(&full_win.rows, &full_win.groups);
            assert_eq!(full_texts[0], "export TOKEN=[redacted]");
            assert_eq!(full_texts[1], "status-check-ok");
            assert_eq!(full_texts[2], "[redacted] after-half");
            assert_eq!(full_texts[3], "tool-runs-clean");
            assert_eq!(full_texts[4], "post-tool-intact");

            // Single-row pages via SQL selector (uses O(1) PK attempt lookup).
            for (idx, expected) in full_texts.iter().enumerate() {
                let (win, stats) = select_transcript_window_sql_with_stats(
                    tx.sql,
                    "thread-w",
                    &v1::TranscriptReadBounds {
                        start: Some(Start::AfterOrdinal(idx as u64)),
                        max_items: Some(1),
                        max_tokens: None,
                    },
                )
                .expect("single");
                let got = redact_window_groups(&win.rows, &win.groups);
                assert_eq!(&got[0], expected, "single-row ordinal {}", idx + 1);
                assert!(
                    stats.attempt_lookups <= 2,
                    "bounded PK lookups: {}",
                    stats.attempt_lookups
                );
            }
            Ok(())
        })
        .expect("detached")
        .expect("ok");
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
    fn select_transcript_window_sql_bounds_decodes_and_attempt_lookups() {
        let mut state = DaemonState::default();
        crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            // Seed 500 rows on thread-other (must skip without full decode!)
            for ordinal in 1..=500_u64 {
                insert_entity(
                    tx.sql,
                    &v1::TranscriptItem {
                        r#ref: Some(v1::Ref {
                            kind: "transcript".into(),
                            id: format!("other-{ordinal:04}"),
                            revision: 1,
                            environment_id: "env".into(),
                        }),
                        thread_id: "thread-other".into(),
                        ordinal,
                        body: Some(Body::Text(v1::TextSegment {
                            text: "x".repeat(512),
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                );
            }
            // Seed an attempt segment 1, then 500 intervening Evidence rows, then segment 2.
            insert_entity(
                tx.sql,
                &v1::TranscriptItem {
                    r#ref: Some(v1::Ref {
                        kind: "transcript".into(),
                        id: "transcript-att-big-1".into(),
                        revision: 1,
                        environment_id: "env".into(),
                    }),
                    thread_id: "thread-big".into(),
                    turn_id: "turn-1".into(),
                    ordinal: 1,
                    body: Some(Body::Text(v1::TextSegment {
                        author_id: "agent-1".into(),
                        author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                        text: "secret akort-agent:tok-far:012345".into(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            );
            for ordinal in 2..=501_u64 {
                insert_entity(
                    tx.sql,
                    &v1::TranscriptItem {
                        r#ref: Some(v1::Ref {
                            kind: "transcript".into(),
                            id: format!("ev-{ordinal:04}"),
                            revision: 1,
                            environment_id: "env".into(),
                        }),
                        thread_id: "thread-big".into(),
                        turn_id: "turn-1".into(),
                        ordinal,
                        body: Some(Body::Evidence(v1::Ref {
                            id: format!("ref-{ordinal}"),
                            ..Default::default()
                        })),
                        ..Default::default()
                    },
                );
            }
            insert_entity(
                tx.sql,
                &v1::TranscriptItem {
                    r#ref: Some(v1::Ref {
                        kind: "transcript".into(),
                        id: "transcript-att-big-2".into(),
                        revision: 1,
                        environment_id: "env".into(),
                    }),
                    thread_id: "thread-big".into(),
                    turn_id: "turn-1".into(),
                    ordinal: 502,
                    body: Some(Body::Text(v1::TextSegment {
                        author_id: "agent-1".into(),
                        author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                        text: "6789abcdef end".into(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            );

            // Read 1-row page at ordinal 502 (after 500 intervening Evidence rows):
            let (win, stats) = select_transcript_window_sql_with_stats(
                tx.sql,
                "thread-big",
                &v1::TranscriptReadBounds {
                    start: Some(Start::AfterOrdinal(501)),
                    max_items: Some(1),
                    max_tokens: None,
                },
            )
            .expect("select");
            assert_eq!(win.rows.len(), 1);
            assert_eq!(win.rows[0].ordinal, 502);
            // Zero rows of thread-other AND zero intervening Evidence rows decoded!
            assert_eq!(
                stats.rows_decoded, 1,
                "only the 1 page row should be decoded: {stats:?}"
            );
            assert!(
                stats.attempt_lookups <= 2,
                "attempt lookaround should be O(1) PK lookups: {stats:?}"
            );
            assert!(stats.scan_vm_steps > 0);
            let redacted = redact_window_groups(&win.rows, &win.groups);
            assert_eq!(redacted, ["[redacted] end"]);
            Ok(())
        })
        .expect("detached")
        .expect("ok");
    }

    #[test]
    fn authorize_denials_perform_equivalent_work_for_unknown_and_existing_targets() {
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
        // Insert an existing hidden agent at the very start of the BTreeMap ("agent-000-hidden")
        // plus many decoys so an early-return scan would diverge sharply from an unknown thread.
        insert_agent(
            &mut state,
            "agent-000-hidden",
            "thread-000-hidden",
            "mission-b",
        );
        for i in 1..=30 {
            insert_agent(
                &mut state,
                &format!("agent-decoy-{i:03}"),
                &format!("thread-decoy-{i:03}"),
                "mission-b",
            );
        }
        insert_agent(&mut state, "agent-caller", "thread-caller", "mission-a");
        insert_agent(
            &mut state,
            "agent-same-hidden",
            "thread-same-hidden",
            "mission-a",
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

        // F437: assert exact comparisons and lookups performed across unknown, hidden same-mission,
        // and hidden cross-mission targets (first entry in BTreeMap).
        let total_agents = state.tables.agents.len();
        let actor = Actor::agent("tok-caller", "agent-caller", "lead", "mission-a", 1, 1);
        let thread_targets = [
            TranscriptTarget::Thread("thread-unknown".into()),
            TranscriptTarget::Thread("thread-same-hidden".into()),
            TranscriptTarget::Thread("thread-000-hidden".into()),
        ];
        let agent_targets = [
            TranscriptTarget::Agent("agent-unknown".into()),
            TranscriptTarget::Agent("agent-same-hidden".into()),
            TranscriptTarget::Agent("agent-000-hidden".into()),
        ];
        let expected_thread_work = AuthzWork {
            agent_map_lookups: 0,
            thread_comparisons: total_agents,
            mission_lookups: 1,
            parent_lookups: 1,
            grant_queries: 2,
        };
        let expected_agent_work = AuthzWork {
            agent_map_lookups: 1,
            thread_comparisons: 0,
            mission_lookups: 1,
            parent_lookups: 1,
            grant_queries: 2,
        };
        crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            tx.sql
                .execute(
                    "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                     VALUES ('tok-caller', 'agent-caller', 'lead', 'mission-a', 1, 1, 'deadbeef', 0)",
                    [],
                )
                .expect("seed token");
            let mut denied_msg: Option<String> = None;
            for target in &thread_targets {
                let (result, work) =
                    authorize_cross_mission_read_with_work(tx.sql, tx.state(), &actor, target);
                let err = result.expect_err("all thread targets denied");
                assert_eq!(err.code(), tonic::Code::PermissionDenied, "{target:?}");
                assert_eq!(
                    work, expected_thread_work,
                    "thread denial work diverged for {target:?}"
                );
                match &denied_msg {
                    Some(prev) => assert_eq!(err.message(), prev, "{target:?}"),
                    None => denied_msg = Some(err.message().to_owned()),
                }
            }
            for target in &agent_targets {
                let (result, work) =
                    authorize_cross_mission_read_with_work(tx.sql, tx.state(), &actor, target);
                let err = result.expect_err("all agent targets denied");
                assert_eq!(err.code(), tonic::Code::PermissionDenied, "{target:?}");
                assert_eq!(
                    work, expected_agent_work,
                    "agent denial work diverged for {target:?}"
                );
                assert_eq!(err.message(), denied_msg.as_deref().unwrap(), "{target:?}");
            }
            // Drop thread_read_grants to prove every denial path executes the SQL grant lookup
            // uniformly rather than short-circuiting on unknown or same-mission targets.
            tx.sql
                .execute("DROP TABLE thread_read_grants", [])
                .expect("drop grants table");
            for target in thread_targets.iter().chain(agent_targets.iter()) {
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
    fn empty_row_from_different_speaker_separates_text_across_pages() {
        let mut state = DaemonState::default();
        crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            let legacy_text = |ordinal: u64, author: &str, text: &str| v1::TranscriptItem {
                r#ref: Some(v1::Ref {
                    kind: "transcript".into(),
                    id: format!("ti-{ordinal:04}"),
                    revision: 1,
                    environment_id: "env".into(),
                }),
                thread_id: "thread-empty-sep".into(),
                turn_id: "turn-1".into(),
                ordinal,
                body: Some(Body::Text(v1::TextSegment {
                    author_id: author.into(),
                    text: text.into(),
                    ..Default::default()
                })),
                ..Default::default()
            };
            // Ordinal 1 (agent-a) ends with bearer; ordinal 2 (agent-b) is EMPTY (different
            // speaker!); ordinal 3 (agent-a) is independent text; ordinal 4 (agent-a) is EMPTY
            // (same speaker); ordinal 5 (agent-a) carries a split bearer tail from ordinal 3's
            // sibling test below.
            insert_entity(
                tx.sql,
                &legacy_text(1, "agent-a", "leak akort-agent:tok-sep:0123"),
            );
            insert_entity(tx.sql, &legacy_text(2, "agent-b", ""));
            insert_entity(tx.sql, &legacy_text(3, "agent-a", "independent-word"));
            insert_entity(
                tx.sql,
                &legacy_text(4, "agent-a", "split akort-agent:tok-same:0123"),
            );
            insert_entity(tx.sql, &legacy_text(5, "agent-a", ""));
            insert_entity(tx.sql, &legacy_text(6, "agent-a", "4567 tail"));

            let (full_win, _) = select_transcript_window_sql_with_stats(
                tx.sql,
                "thread-empty-sep",
                &v1::TranscriptReadBounds::default(),
            )
            .expect("full page");
            let full = redact_window_groups(&full_win.rows, &full_win.groups);
            assert_eq!(full[0], "leak [redacted]");
            assert_eq!(full[1], "");
            assert_eq!(
                full[2], "independent-word",
                "empty row from different speaker must separate row 1 and row 3"
            );
            assert_eq!(full[3], "split [redacted]");
            assert_eq!(full[4], "");
            assert_eq!(
                full[5], "[redacted] tail",
                "empty row from same speaker still links split bearer"
            );

            // Every 1-row page (AfterOrdinal, None, and Tail) must match full-page output exactly.
            for (idx, expected) in full.iter().enumerate() {
                let bounds = if idx == 0 {
                    v1::TranscriptReadBounds {
                        start: None,
                        max_items: Some(1),
                        max_tokens: None,
                    }
                } else {
                    v1::TranscriptReadBounds {
                        start: Some(Start::AfterOrdinal(idx as u64)),
                        max_items: Some(1),
                        max_tokens: None,
                    }
                };
                let (win, _) =
                    select_transcript_window_sql_with_stats(tx.sql, "thread-empty-sep", &bounds)
                        .expect("1-row page");
                let got = redact_window_groups(&win.rows, &win.groups);
                assert_eq!(
                    &got[0],
                    expected,
                    "1-row page at ordinal {} diverged from full page",
                    idx + 1
                );
            }

            // Also verify Start::Tail(4) starting right at ordinal 3 (after agent-b's empty row).
            let (tail_win, _) = select_transcript_window_sql_with_stats(
                tx.sql,
                "thread-empty-sep",
                &v1::TranscriptReadBounds {
                    start: Some(Start::Tail(4)),
                    max_items: Some(1),
                    max_tokens: None,
                },
            )
            .expect("tail page at ordinal 3");
            let tail_got = redact_window_groups(&tail_win.rows, &tail_win.groups);
            assert_eq!(tail_got, ["independent-word"]);
            Ok(())
        })
        .expect("detached")
        .expect("ok");
    }

    #[test]
    fn list_thread_read_grants_uses_sql_keyset_limit_and_normalizes_thread_selector() {
        let mut state = DaemonState::default();
        crate::storage::run_detached(&mut state, "env-1", chrono::Utc::now(), |tx| {
            tx.sql
                .execute(
                    "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at)
                     VALUES (1, 'env-1', 'epoch-1', '2026-01-01T00:00:00Z')",
                    [],
                )
                .expect("seed env");
            // Seed 200 historical grants across agents and threads (revoking prior rows on the
            // same binding so the active-grant unique index holds while accumulating history).
            for i in 0..200_u32 {
                let (kind, grantee) = match i % 3 {
                    0 => ("agent", "agent-a"),
                    1 => ("principal", "agent-a"),
                    _ => ("agent", "agent-b"),
                };
                let thread = if i % 2 == 0 { "thread-1" } else { "thread-2" };
                let mission = if i % 2 == 0 { "mission-1" } else { "mission-2" };
                let grant_id = format!("trg-{i:04}");
                insert_thread_read_grant(
                    tx.sql,
                    &ThreadReadGrant {
                        grant_id: grant_id.clone(),
                        grantor_principal: "owner".into(),
                        grantee_kind: kind.into(),
                        grantee_id: grantee.into(),
                        target_thread_id: thread.into(),
                        target_mission_id: mission.into(),
                        created_at_ms: 1_700_000_000_123 + i64::from(i),
                    },
                )
                .expect("insert");
                // Revoke historical grants so only the latest rows per binding stay active.
                if i < 194 {
                    revoke_grant_row(tx.sql, &grant_id, "owner", 1_700_000_005_456 + i64::from(i))
                        .expect("revoke historical");
                }
            }

            let owner = Actor::owner();
            let agent_a = Actor::agent("tok-a", "agent-a", "lead", "mission-x", 1, 1);

            // F442: page_size=3 fetches at most 4 rows from SQLite (LIMIT 4), not all 200!
            let (p1, stats1) = list_thread_read_grants_with_stats(
                tx.sql,
                &owner,
                &v1::ListThreadReadGrantsRequest {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: 3,
                            page_token: String::new(),
                        }),
                        ..Default::default()
                    }),
                },
            )
            .expect("owner page 1");
            assert_eq!(p1.rows.len(), 3);
            assert!(stats1.rows_fetched <= 4, "fetched {}", stats1.rows_fetched);
            assert!(stats1.vm_steps > 0);
            assert_eq!(p1.rows[1].r#ref.as_ref().expect("ref").revision, 2);
            assert_eq!(p1.rows[1].revoked_by.as_deref(), Some("owner"));
            let token1 = p1.page.as_ref().expect("page").next_page_token.clone();
            assert!(!token1.is_empty());

            // Page 2 seeks directly via keyset `grant_id > last` and fetches <= 4 rows.
            let (p2, stats2) = list_thread_read_grants_with_stats(
                tx.sql,
                &owner,
                &v1::ListThreadReadGrantsRequest {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: 3,
                            page_token: token1.clone(),
                        }),
                        ..Default::default()
                    }),
                },
            )
            .expect("owner page 2");
            assert_eq!(p2.rows.len(), 3);
            assert!(stats2.rows_fetched <= 4, "fetched {}", stats2.rows_fetched);
            assert_eq!(p2.rows[0].r#ref.as_ref().expect("ref").id, "trg-0003");

            // Cross-actor token replay is rejected.
            let cross = list_thread_read_grants(
                tx.sql,
                &agent_a,
                &v1::ListThreadReadGrantsRequest {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: 3,
                            page_token: token1,
                        }),
                        ..Default::default()
                    }),
                },
            )
            .expect_err("token must be scope-bound to actor");
            assert!(matches!(cross, DaemonError::Invalid(_)));

            // F439: window.target.thread_id works and retains agent_a's grantee filter.
            let by_thread_id = list_thread_read_grants(
                tx.sql,
                &agent_a,
                &v1::ListThreadReadGrantsRequest {
                    window: Some(v1::Window {
                        target: Some(v1::Target {
                            thread_id: Some("thread-1".into()),
                            ..Default::default()
                        }),
                        page: Some(v1::PageRequest {
                            page_size: 10,
                            page_token: String::new(),
                        }),
                        ..Default::default()
                    }),
                },
            )
            .expect("agent filters via target.thread_id");
            assert!(!by_thread_id.rows.is_empty());
            assert!(
                by_thread_id
                    .rows
                    .iter()
                    .all(|r| r.thread_id == "thread-1" && r.grantee_id == "agent-a")
            );

            // Conflicting thread_id and entity_id must be rejected.
            let conflict = list_thread_read_grants(
                tx.sql,
                &owner,
                &v1::ListThreadReadGrantsRequest {
                    window: Some(v1::Window {
                        target: Some(v1::Target {
                            thread_id: Some("thread-1".into()),
                            entity_id: Some("thread-2".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                },
            )
            .expect_err("conflicting target selectors");
            assert!(matches!(conflict, DaemonError::Invalid(_)));

            // Backward keyset pagination returns descending order.
            let back = list_thread_read_grants(
                tx.sql,
                &owner,
                &v1::ListThreadReadGrantsRequest {
                    window: Some(v1::Window {
                        direction: Some(v1::Direction::Backward as i32),
                        page: Some(v1::PageRequest {
                            page_size: 2,
                            page_token: String::new(),
                        }),
                        ..Default::default()
                    }),
                },
            )
            .expect("backward page");
            assert_eq!(back.rows.len(), 2);
            assert_eq!(back.rows[0].r#ref.as_ref().expect("ref").id, "trg-0199");
            assert_eq!(back.rows[1].r#ref.as_ref().expect("ref").id, "trg-0198");
            Ok(())
        })
        .expect("detached")
        .expect("ok");
    }

    fn imported_item(id: &str, thread: &str, ordinal: u64, author: String) -> v1::TranscriptItem {
        v1::TranscriptItem {
            r#ref: Some(v1::Ref {
                kind: "transcript".into(),
                id: id.to_owned(),
                revision: 1,
                environment_id: "env".into(),
            }),
            thread_id: thread.to_owned(),
            turn_id: "turn-import".into(),
            ordinal,
            body: Some(Body::Text(v1::TextSegment {
                author_id: author,
                text: format!("imported row {ordinal}"),
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    fn import_author(import_id: &str, creator: &str, mission: &str, scrubbed: bool) -> String {
        crate::import::encode_imported_author(&crate::import::ImportedThreadScope {
            import_id: import_id.into(),
            creator: creator.into(),
            mission_id: Some(mission.into()),
            scrubbed,
        })
    }

    #[test]
    fn imported_thread_targets_authorize_by_scrubbed_import_scope() {
        let mut state = DaemonState::default();
        let agents = [
            ("agent-lead-a", "lead", "mission-a"),
            ("agent-impl-a", "implementer", "mission-a"),
            ("agent-lead-b", "lead", "mission-b"),
        ];
        for (id, role, mission) in agents {
            state.tables.agents.insert(
                id.to_owned(),
                v1::Agent {
                    r#ref: Some(v1::Ref {
                        kind: "agents".into(),
                        id: id.to_owned(),
                        revision: 1,
                        environment_id: "env".into(),
                    }),
                    thread_id: format!("thread-{id}"),
                    role_key: role.into(),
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
            state.internal.missions.insert(
                mission.to_owned(),
                crate::state::MissionMeta {
                    owner_epoch: 1,
                    ..Default::default()
                },
            );
        }
        let mut put = |item: v1::TranscriptItem| {
            state.tables.transcript.insert(ref_id(&item.r#ref), item);
        };
        put(imported_item(
            "ti-i1-1",
            "import-i1",
            1,
            import_author("i1", "dev-p", "mission-a", true),
        ));
        put(imported_item(
            "ti-i1-2",
            "import-i1",
            2,
            import_author("i1", "dev-p", "mission-a", true),
        ));
        put(imported_item(
            "ti-raw-1",
            "import-raw",
            1,
            import_author("raw", "dev-p", "mission-a", false),
        ));
        put(imported_item(
            "ti-mix-1",
            "import-mix",
            1,
            import_author("mix", "dev-p", "mission-a", true),
        ));
        put(imported_item(
            "ti-mix-2",
            "import-mix",
            2,
            import_author("mix", "dev-q", "mission-a", true),
        ));

        let owner = Actor::owner();
        let creator = Actor::device("dev-p", "device-p");
        let stranger = Actor::device("dev-q", "device-q");
        let lead_a = Actor::agent(
            "tok-agent-lead-a",
            "agent-lead-a",
            "lead",
            "mission-a",
            1,
            1,
        );
        let impl_a = Actor::agent(
            "tok-agent-impl-a",
            "agent-impl-a",
            "implementer",
            "mission-a",
            1,
            1,
        );
        let lead_b = Actor::agent(
            "tok-agent-lead-b",
            "agent-lead-b",
            "lead",
            "mission-b",
            1,
            1,
        );
        let i1 = TranscriptTarget::Thread("import-i1".into());

        crate::storage::run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
            for (id, role, mission) in agents {
                tx.sql
                    .execute(
                        "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                         VALUES (?1, ?2, ?3, ?4, 1, 1, 'deadbeef', 0)",
                        rusqlite::params![format!("tok-{id}"), id, role, mission],
                    )
                    .expect("seed token");
            }
            let read = |actor: &Actor, target: &TranscriptTarget| {
                authorize_cross_mission_read(tx.sql, tx.state(), actor, target)
            };
            for actor in [&owner, &creator, &lead_a] {
                assert_eq!(read(actor, &i1).expect("visible import"), "import-i1", "{actor:?}");
            }
            for actor in [&stranger, &impl_a, &lead_b] {
                assert_eq!(
                    read(actor, &i1).expect_err("hidden import").code(),
                    tonic::Code::PermissionDenied,
                    "{actor:?}"
                );
            }
            for thread in ["import-raw", "import-mix", "import-missing"] {
                let target = TranscriptTarget::Thread(thread.into());
                for actor in [&owner, &creator, &stranger, &lead_a, &impl_a, &lead_b] {
                    assert_eq!(
                        read(actor, &target).expect_err("fail closed").code(),
                        tonic::Code::PermissionDenied,
                        "{thread} {actor:?}"
                    );
                }
            }
            Ok(())
        })
        .expect("detached")
        .expect("ok");
    }

    #[tokio::test]
    async fn read_transcript_page_serves_imported_thread_rows() {
        let dir = std::env::temp_dir().join(format!(
            "akort-cross-read-import-{}",
            uuid::Uuid::now_v7().simple()
        ));
        let daemon = AkortDaemon::open(crate::DaemonConfig::new(&dir)).expect("open daemon");
        daemon
            .host(|tx| {
                for ordinal in 1..=3 {
                    let id = format!("ti-i1-{ordinal}");
                    let mut item = imported_item(
                        &id,
                        "import-i1",
                        ordinal,
                        import_author("i1", "dev-p", "mission-a", true),
                    );
                    item.r#ref = Some(tx.make_ref("transcript", &id, 1));
                    tx.put(item);
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");
        let page = |actor: Actor| {
            let daemon = daemon.clone();
            async move {
                read_transcript_page(
                    &daemon,
                    &actor,
                    TranscriptTarget::Thread("import-i1".into()),
                    v1::TranscriptReadBounds::default(),
                )
                .await
            }
        };
        for actor in [Actor::owner(), Actor::device("dev-p", "device-p")] {
            let got = page(actor).await.expect("imported page");
            assert_eq!(got.thread_id, "import-i1");
            assert_eq!(
                got.rows.iter().map(|row| row.ordinal).collect::<Vec<_>>(),
                [1, 2, 3]
            );
            assert_eq!(body_text(&got.rows[0]), "imported row 1");
        }
        assert_eq!(
            page(Actor::device("dev-q", "device-q"))
                .await
                .expect_err("stranger denied")
                .code(),
            tonic::Code::PermissionDenied
        );
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_grant_thread_selector_merges_thread_and_entity_ids() {
        let request =
            |thread: Option<&str>, entity: Option<&str>| v1::ListThreadReadGrantsRequest {
                window: Some(v1::Window {
                    target: Some(v1::Target {
                        thread_id: thread.map(str::to_owned),
                        entity_id: entity.map(str::to_owned),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            };
        let norm = |req: &v1::ListThreadReadGrantsRequest| {
            normalize_grant_thread_selector(req).map(|id| id.map(str::to_owned))
        };
        assert_eq!(
            norm(&v1::ListThreadReadGrantsRequest::default()).unwrap(),
            None
        );
        assert_eq!(norm(&request(Some(""), Some(""))).unwrap(), None);
        assert_eq!(
            norm(&request(Some("t1"), None)).unwrap().as_deref(),
            Some("t1")
        );
        assert_eq!(
            norm(&request(Some(""), Some("t2"))).unwrap().as_deref(),
            Some("t2")
        );
        assert_eq!(
            norm(&request(Some("t3"), Some("t3"))).unwrap().as_deref(),
            Some("t3")
        );
        assert!(matches!(
            norm(&request(Some("t1"), Some("t2"))),
            Err(DaemonError::Invalid(msg)) if msg.contains("disagree")
        ));
    }
}
