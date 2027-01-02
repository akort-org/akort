//! Streamed agent output as canonical transcript rows: text segments rewritten in place up to [`SEGMENT_BYTES`], one `ToolSummary` per call.

use std::sync::Arc;

use akort_proto::v1;

use super::pool::{ToolCallEvent, ToolResultEvent, TurnAttempt, TurnObserver};
use super::settle::{TurnLedger, tool_results};
use crate::Io;
use crate::clock::ts;
use crate::error::Rejection;
use crate::mcp::advisories::{CommandSample, UsageSample};
use crate::storage::Tx;
use akort_daemon_kernel::tool_outputs::stored_output;
use akort_daemon_kernel::transcript::unreadable;

/// A text segment row is rewritten in place until it holds this many bytes.
pub const SEGMENT_BYTES: usize = 8 * 1024;
pub const TOOL_SUMMARY_BYTES: usize = 512;
pub const TOOL_KEY_BYTES: usize = 128;

/// One buffered unit of an attempt's output, in arrival order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    Text(String),
    Tool {
        call_id: String,
        key: String,
        summary: String,
    },
    ToolResult {
        call_id: String,
        succeeded: bool,
        output: String,
    },
}

impl Output {
    pub fn tool(call: &ToolCallEvent) -> Self {
        Self::Tool {
            call_id: call.id.clone(),
            key: truncated(&call.name, TOOL_KEY_BYTES),
            summary: truncated(&call.arguments_json, TOOL_SUMMARY_BYTES),
        }
    }

    /// Cut to its stored form before it is buffered, so one result never exceeds a tick's budget.
    pub fn result(result: ToolResultEvent) -> Self {
        Self::ToolResult {
            call_id: result.id,
            succeeded: result.succeeded,
            output: stored_output(&result.output),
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
    /// Rows of new calls, and call rows a result rewrote.
    pub tools: usize,
}

/// Writes `rows` for `agent_id`'s attempt, one put per touched segment, tool call and tool result; returns the segment left open.
pub fn write_in_tx(
    tx: &mut Tx,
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
        tx.transcripts()
            .max_persisted_row(&attempt.intent_key)
            .map_err(unreadable)?
    } else {
        cursor.rows
    };
    let latest = match (&cursor.open, rows.is_empty()) {
        (Some(_), false) => tx
            .transcripts()
            .max_ordinal(&agent.thread_id)
            .map_err(unreadable)?,
        _ => 0,
    };
    // An owner, system or other agent row after the open segment closes it, so later text keeps transcript order.
    let open = match cursor.open.filter(|open| open.ordinal == latest) {
        Some(open) => tx.transcripts().get(&open.item_id).map_err(unreadable)?,
        None => None,
    };
    let mut current = open
        .filter(|item| matches!(item.body, Some(v1::transcript_item::Body::Text(_))))
        .map(|item| (item, false));
    let new_row = |tx: &mut Tx, made: &mut u64, body| -> Result<_, Rejection> {
        let newest = tx.transcripts().max_ordinal(&agent.thread_id);
        let ordinal = newest.map_err(unreadable)? + 1;
        *made += 1;
        let id = row_id(&attempt.intent_key, *made);
        Ok(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", &id, 1)),
            thread_id: agent.thread_id.clone(),
            turn_id: attempt.turn_id.clone(),
            wave_id: agent.wave_id.clone().unwrap_or_default(),
            ordinal,
            occurred_at: Some(ts(tx.now)),
            body: Some(body),
            attachments: Vec::new(),
            citations: Vec::new(),
        })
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
                        flush(tx, &mut current, &mut writes)?;
                        let body = v1::transcript_item::Body::Text(v1::TextSegment {
                            author_id: agent_id.to_owned(),
                            text: String::new(),
                            continuation_ref: None,
                            author_role: Some(
                                v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32,
                            ),
                            author_label: Some(agent.title.clone()),
                        });
                        current = Some((new_row(tx, &mut made, body)?, true));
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
            Output::Tool {
                call_id,
                key,
                summary,
            } => {
                let item_id = row_id(&attempt.intent_key, made + 1);
                let opened =
                    tool_results::open_in_tx(tx, attempt, call_id, &item_id, &agent.thread_id)?;
                let Some((detail_ref, outcome)) = opened else {
                    continue;
                };
                flush(tx, &mut current, &mut writes)?;
                current = None;
                let body = v1::transcript_item::Body::Tool(v1::ToolSummary {
                    tool_key: key.clone(),
                    summary: summary.clone(),
                    outcome: Some(outcome as i32),
                    detail_ref,
                });
                let item = new_row(tx, &mut made, body)?;
                tx.put(item);
                writes.tools += 1;
            }
            // Its row keeps its place, so the open segment stays the thread's newest row and open.
            Output::ToolResult {
                call_id,
                succeeded,
                output,
            } => {
                if tool_results::finish_in_tx(tx, attempt, call_id, *succeeded, output)? {
                    writes.tools += 1;
                }
            }
        }
    }
    flush(tx, &mut current, &mut writes)?;
    let open = current
        .map(|(item, _)| OpenSegment {
            item_id: crate::state::ref_id(&item.r#ref),
            ordinal: item.ordinal,
            len: text_len(&item),
        })
        .filter(|open| open.len < SEGMENT_BYTES);
    Ok((Cursor { open, rows: made }, writes))
}

pub(super) fn row_id(intent_key: &str, row: u64) -> String {
    format!("transcript-{intent_key}-{row}")
}

fn text_len(item: &v1::TranscriptItem) -> usize {
    match &item.body {
        Some(v1::transcript_item::Body::Text(segment)) => segment.text.len(),
        _ => SEGMENT_BYTES,
    }
}

/// Puts a dirty segment once; an existing row is rewritten at the next revision.
fn flush(
    tx: &mut Tx,
    current: &mut Option<(v1::TranscriptItem, bool)>,
    writes: &mut RowWrites,
) -> Result<(), Rejection> {
    let Some((item, dirty)) = current.as_mut() else {
        return Ok(());
    };
    if !*dirty {
        return Ok(());
    }
    let mut row = item.clone();
    let written = tx.transcripts().contains(&crate::state::ref_id(&row.r#ref));
    if written.map_err(unreadable)?
        && let Some(r) = row.r#ref.as_mut()
    {
        r.revision += 1;
    }
    *item = row.clone();
    *dirty = false;
    tx.put(row);
    writes.segments += 1;
    Ok(())
}

/// Feeds an accepted attempt's streamed text, tool calls and tool results into the [`TurnLedger`]'s bounded writer.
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

    fn on_tool_result<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        result: ToolResultEvent,
    ) -> Io<'a, ()> {
        Box::pin(
            self.ledger
                .push_output(agent_id, attempt, Output::result(result)),
        )
    }

    fn flush_durably<'a>(&'a self, agent_id: &'a str) -> Io<'a, bool> {
        Box::pin(self.ledger.flush_agent_durably(agent_id))
    }

    fn written<'a>(&'a self, agent_id: &'a str) -> Io<'a, ()> {
        Box::pin(self.ledger.agent_written(agent_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_rows_truncate_on_utf8_boundaries() {
        let Output::Tool { key, summary, .. } = Output::tool(&ToolCallEvent {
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
}
