//! Streamed agent output as canonical transcript rows: text segments rewritten in place up to [`SEGMENT_BYTES`], one `ToolSummary` per call.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use akort_proto::v1;

use super::pool::{ToolCallEvent, TurnAttempt, TurnObserver};
use super::settle::TurnLedger;
use crate::Io;
use crate::clock::ts;
use crate::error::Rejection;
use crate::mcp::advisories::{CommandSample, UsageSample};
use crate::storage::Tx;

/// A text segment row is rewritten in place until it holds this many bytes.
pub const SEGMENT_BYTES: usize = 8 * 1024;
pub const TOOL_SUMMARY_BYTES: usize = 512;
pub const TOOL_KEY_BYTES: usize = 128;

/// One buffered unit of an attempt's output, in arrival order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    Text(String),
    Tool { key: String, summary: String },
}

impl Output {
    pub fn tool(call: &ToolCallEvent) -> Self {
        Self::Tool {
            key: truncated(&call.name, TOOL_KEY_BYTES),
            summary: truncated(&call.arguments_json, TOOL_SUMMARY_BYTES),
        }
    }
}

fn truncated(text: &str, max: usize) -> String {
    text[..text.floor_char_boundary(max)].to_owned()
}

/// The attempt's text segment still open for in-place appends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSegment {
    pub item_id: String,
    pub ordinal: u64,
    pub len: usize,
}

/// What the attempt's committed rows leave for its next tick.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub open: Option<OpenSegment>,
    /// Rows created so far; ids derive from it so output ticks never touch the internal-state snapshot.
    pub rows: u64,
}

/// Rows a tick wrote, for the write budget.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RowWrites {
    pub segments: usize,
    pub tools: usize,
}

/// Highest ordinal of every thread a tick writes to, from one O(R) pass per tick.
#[derive(Default)]
pub struct Ordinals(HashMap<String, u64>);

impl Ordinals {
    /// Scans the transcript once for the threads of `agents`.
    pub fn scan<'a>(tx: &Tx, agents: impl IntoIterator<Item = &'a str>) -> Self {
        let mut max: HashMap<String, u64> = agents
            .into_iter()
            .filter_map(|agent| tx.get::<v1::Agent>(agent))
            .map(|agent| (agent.thread_id.clone(), 0))
            .collect();
        if !max.is_empty() {
            for item in tx.rows::<v1::TranscriptItem>().values() {
                if let Some(ordinal) = max.get_mut(&item.thread_id) {
                    *ordinal = (*ordinal).max(item.ordinal);
                }
            }
        }
        Self(max)
    }

    fn max(&mut self, tx: &Tx, thread_id: &str) -> &mut u64 {
        self.0.entry(thread_id.to_owned()).or_insert_with(|| {
            tx.rows::<v1::TranscriptItem>()
                .values()
                .filter(|item| item.thread_id == thread_id)
                .map(|item| item.ordinal)
                .max()
                .unwrap_or(0)
        })
    }

    fn next(&mut self, tx: &Tx, thread_id: &str) -> u64 {
        let max = self.max(tx, thread_id);
        *max += 1;
        *max
    }
}

/// Highest numeric suffix among persisted `transcript-{intent_key}-<n>` rows, or `0` when none exist.
pub fn max_persisted_row(items: &BTreeMap<String, v1::TranscriptItem>, intent_key: &str) -> u64 {
    let prefix = format!("transcript-{intent_key}-");
    items
        .range(prefix.clone()..)
        .take_while(|(id, _)| id.starts_with(&prefix))
        .filter_map(|(id, _)| {
            let suffix = id.strip_prefix(&prefix)?;
            (!suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
                .then(|| suffix.parse::<u64>().ok())
                .flatten()
        })
        .max()
        .unwrap_or(0)
}

/// Writes `rows` for `agent_id`'s attempt, one put per touched segment and per tool call; returns the segment left open.
pub fn write_in_tx(
    tx: &mut Tx,
    ordinals: &mut Ordinals,
    agent_id: &str,
    attempt: &TurnAttempt,
    cursor: Cursor,
    rows: &[Output],
) -> Result<(Cursor, RowWrites), Rejection> {
    let mut writes = RowWrites::default();
    let Some(agent) = tx.get::<v1::Agent>(agent_id).cloned() else {
        tracing::warn!(agent_id, "output for a removed agent; not persisted");
        return Ok((
            Cursor {
                open: None,
                ..cursor
            },
            writes,
        ));
    };
    let mut made = if cursor.rows == 0 && cursor.open.is_none() {
        max_persisted_row(tx.rows::<v1::TranscriptItem>(), &attempt.intent_key)
    } else {
        cursor.rows
    };
    let latest = match (&cursor.open, rows.is_empty()) {
        (Some(_), false) => *ordinals.max(tx, &agent.thread_id),
        _ => 0,
    };
    // An owner, system or other agent row after the open segment closes it, so later text keeps transcript order.
    let mut current = cursor
        .open
        .filter(|open| open.ordinal == latest)
        .and_then(|open| {
            let item = tx.get::<v1::TranscriptItem>(&open.item_id)?.clone();
            matches!(item.body, Some(v1::transcript_item::Body::Text(_))).then_some((item, false))
        });
    let new_row = |tx: &mut Tx, ordinals: &mut Ordinals, made: &mut u64, body| {
        *made += 1;
        let id = format!("transcript-{}-{made}", attempt.intent_key);
        v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", &id, 1)),
            thread_id: agent.thread_id.clone(),
            turn_id: attempt.turn_id.clone(),
            wave_id: agent.wave_id.clone().unwrap_or_default(),
            ordinal: ordinals.next(tx, &agent.thread_id),
            occurred_at: Some(ts(tx.now)),
            body: Some(body),
            attachments: Vec::new(),
            citations: Vec::new(),
        }
    };
    for row in rows {
        match row {
            Output::Text(text) => {
                let mut rest = text.as_str();
                while !rest.is_empty() {
                    let room = current
                        .as_ref()
                        .map_or(0, |(item, _)| SEGMENT_BYTES - text_len(item));
                    let take = rest.floor_char_boundary(room);
                    if take == 0 {
                        flush(tx, &mut current, &mut writes);
                        let body = v1::transcript_item::Body::Text(v1::TextSegment {
                            author_id: agent_id.to_owned(),
                            text: String::new(),
                            continuation_ref: None,
                            author_role: Some(
                                v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32,
                            ),
                            author_label: Some(agent.title.clone()),
                        });
                        current = Some((new_row(tx, ordinals, &mut made, body), true));
                        continue;
                    }
                    if let Some((item, dirty)) = current.as_mut()
                        && let Some(v1::transcript_item::Body::Text(segment)) = item.body.as_mut()
                    {
                        segment.text.push_str(&rest[..take]);
                        *dirty = true;
                    }
                    rest = &rest[take..];
                }
            }
            Output::Tool { key, summary } => {
                flush(tx, &mut current, &mut writes);
                current = None;
                let body = v1::transcript_item::Body::Tool(v1::ToolSummary {
                    tool_key: key.clone(),
                    summary: summary.clone(),
                    outcome: Some(v1::ToolOutcome::Pending as i32),
                    detail_ref: None,
                });
                let item = new_row(tx, ordinals, &mut made, body);
                tx.put(item);
                writes.tools += 1;
            }
        }
    }
    flush(tx, &mut current, &mut writes);
    let open = current
        .map(|(item, _)| OpenSegment {
            item_id: crate::state::ref_id(&item.r#ref),
            ordinal: item.ordinal,
            len: text_len(&item),
        })
        .filter(|open| open.len < SEGMENT_BYTES);
    Ok((Cursor { open, rows: made }, writes))
}

fn text_len(item: &v1::TranscriptItem) -> usize {
    match &item.body {
        Some(v1::transcript_item::Body::Text(segment)) => segment.text.len(),
        _ => SEGMENT_BYTES,
    }
}

/// Puts a dirty segment once; an existing row is rewritten at the next revision.
fn flush(tx: &mut Tx, current: &mut Option<(v1::TranscriptItem, bool)>, writes: &mut RowWrites) {
    let Some((item, dirty)) = current.as_mut() else {
        return;
    };
    if !*dirty {
        return;
    }
    let mut row = item.clone();
    if tx
        .get::<v1::TranscriptItem>(&crate::state::ref_id(&row.r#ref))
        .is_some()
        && let Some(r) = row.r#ref.as_mut()
    {
        r.revision += 1;
    }
    *item = row.clone();
    *dirty = false;
    tx.put(row);
    writes.segments += 1;
}

/// Feeds an accepted attempt's streamed text and tool calls into the [`TurnLedger`]'s bounded writer.
pub struct TranscriptBridge {
    ledger: Arc<TurnLedger>,
}

impl TranscriptBridge {
    pub fn new(ledger: Arc<TurnLedger>) -> Self {
        Self { ledger }
    }
}

impl TurnObserver for TranscriptBridge {
    fn on_usage<'a>(&'a self, _agent_id: &'a str, _sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(
        &'a self,
        _agent_id: &'a str,
        _path: &'a str,
        _changed_loc: u64,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _agent_id: &'a str, _sample: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_text<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        delta: &'a str,
    ) -> Io<'a, ()> {
        Box::pin(
            self.ledger
                .push_output(agent_id, attempt, Output::Text(delta.to_owned())),
        )
    }

    fn on_tool_call<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        call: ToolCallEvent,
    ) -> Io<'a, ()> {
        Box::pin(
            self.ledger
                .push_output(agent_id, attempt, Output::tool(&call)),
        )
    }

    fn flush_durably<'a>(&'a self) -> Io<'a, bool> {
        Box::pin(self.ledger.flush_durably())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_rows_truncate_on_utf8_boundaries() {
        let Output::Tool { key, summary } = Output::tool(&ToolCallEvent {
            id: "c".into(),
            name: "ü".repeat(100),
            arguments_json: "😀".repeat(200),
        }) else {
            panic!("tool row");
        };
        assert_eq!(
            (key.len(), summary.len()),
            (TOOL_KEY_BYTES, TOOL_SUMMARY_BYTES)
        );
    }

    #[test]
    fn max_persisted_row_picks_highest_numeric_suffix_for_exact_intent() {
        let mut items = BTreeMap::new();
        for id in [
            "transcript-k1-1",
            "transcript-k1-2",
            "transcript-k1-10",
            "transcript-k1-extra-99",
            "transcript-k1-notnum",
            "transcript-k2-50",
        ] {
            items.insert(id.to_owned(), v1::TranscriptItem::default());
        }
        assert_eq!(max_persisted_row(&items, "k1"), 10);
        assert_eq!(max_persisted_row(&items, "k2"), 50);
        assert_eq!(max_persisted_row(&items, "missing"), 0);
    }
}
