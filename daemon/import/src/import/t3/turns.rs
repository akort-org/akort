// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded per-thread message reads, shared by roots and child agents.

use rusqlite::Row;

use super::reader::{Query, Reader, messages_unreadable};
use super::schema::Schema;
use super::threads::bounds::{Count, count_rows, excerpt, whole_sql, window_sql};
use super::threads::sql::{is_object_sql, payload_text};
use crate::error::Rejection;
use crate::import::snapshots::{LoadedThreadTurns, MAX_RECORD_BYTES, MigrationTurn, scrubbed_turn};
use crate::import::source::{MAX_TURN_BYTES, clip};
use crate::import::umcode::SYSTEM_ROLE;

/// The settled user and assistant messages of one table.
pub(super) struct MessageSource {
    pub name: &'static str,
    pub from: String,
    /// Role, time and text, newest first; a message that cannot be read has no text.
    pub newest: String,
    turn_bytes: usize,
}

/// Every message table of this schema, V2 first; each text is cut to `turn_bytes` inside SQLite.
pub(super) fn message_sources(schema: &Schema, turn_bytes: usize) -> Vec<MessageSource> {
    let v2_text = format!(
        "CASE WHEN length(CAST(payload_json AS BLOB)) <= {MAX_RECORD_BYTES} THEN
           CASE WHEN {} THEN COALESCE({}, x'') END END",
        is_object_sql("payload_json"),
        window_sql(&payload_text("$.text"), turn_bytes)
    );
    [
        (
            "messages_v2",
            "orchestration_v2_projection_messages",
            "payload_json",
            "streaming",
            v2_text,
        ),
        (
            "messages_v1",
            "projection_thread_messages",
            "text",
            "is_streaming",
            window_sql("text", turn_bytes),
        ),
    ]
    .into_iter()
    .filter(|(_, table, body, ..)| {
        ["thread_id", "role", body]
            .iter()
            .all(|column| schema.has(table, column))
    })
    .map(|(name, table, _, streaming, text)| {
        let settled = if schema.has(table, streaming) {
            format!(" AND COALESCE({streaming}, 0) = 0")
        } else {
            String::new()
        };
        let from = format!(
            "FROM {table} WHERE thread_id = ?1 AND lower(role) IN ('user', 'assistant'){settled}"
        );
        let tie_break = if schema.has(table, "message_id") {
            "message_id DESC"
        } else {
            "rowid DESC"
        };
        let by_time = if schema.has(table, "created_at") {
            "created_at DESC, "
        } else {
            ""
        };
        MessageSource {
            name,
            newest: format!(
                "SELECT lower(role), {created}, {text} {from} ORDER BY {by_time}{tie_break} LIMIT ?2",
                created = whole_sql(&schema.text(table, "created_at"), 64),
            ),
            from,
            turn_bytes,
        }
    })
    .collect()
}

impl MessageSource {
    pub(super) fn count(&self, reader: &Reader<'_>, thread_id: &str) -> Result<Count, Rejection> {
        count_rows(reader, self.name, &self.from, &[&thread_id]).map_err(messages_unreadable)
    }

    /// Passes the newest messages to `take` one by one, so only one raw text is held at a time.
    pub(super) fn each_newest(
        &self,
        reader: &Reader<'_>,
        thread_id: &str,
        limit: usize,
        mut take: impl FnMut(Message),
    ) -> Result<(), Rejection> {
        let query = Query {
            name: self.name,
            sql: &self.newest,
        };
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        reader
            .content_rows(query, &[&thread_id, &limit], |row| {
                take(self.message(row)?);
                Ok(())
            })
            .map(drop)
            .map_err(messages_unreadable)
    }

    fn message(&self, row: &Row<'_>) -> rusqlite::Result<Message> {
        let Some(bytes) = row.get::<_, Option<Vec<u8>>>(2)? else {
            return Ok(Message::Unreadable);
        };
        let (turn, cut) = bounded_turn(
            &row.get::<_, String>(0)?,
            &bytes,
            row.get(1)?,
            self.turn_bytes,
        );
        Ok(turn.map_or(Message::Blank, |turn| Message::Turn(turn, cut)))
    }
}

pub(super) enum Message {
    /// The scrubbed turn and whether its text was shortened.
    Turn(MigrationTurn, bool),
    Blank,
    /// Over the record limit, or not the expected JSON.
    Unreadable,
}

/// A scrubbed turn of at most `limit` bytes, and whether its text was shortened.
pub(super) fn bounded_turn(
    role: &str,
    bytes: &[u8],
    at: Option<String>,
    limit: usize,
) -> (Option<MigrationTurn>, bool) {
    let part = excerpt(bytes, limit);
    let turn = scrubbed_turn(role, &part.text, at).map(|turn| MigrationTurn {
        text: clip(turn.text, limit),
        fully_scrubbed: turn.fully_scrubbed && part.whole_words,
        ..turn
    });
    (turn, part.cut)
}

/// The newest messages, oldest first; a system turn follows when some were unreadable or too many to count.
pub(super) fn load_one_thread(
    reader: &Reader<'_>,
    schema: &Schema,
    thread_id: &str,
    max_messages: usize,
) -> Result<LoadedThreadTurns, Rejection> {
    for source in message_sources(schema, MAX_TURN_BYTES) {
        let total = source.count(reader, thread_id)?;
        if total.rows == 0 {
            continue;
        }
        let mut turns = Vec::new();
        let (mut visited, mut unreadable, mut shortened) = (0, 0, 0);
        if max_messages > 0 {
            source.each_newest(reader, thread_id, max_messages, |message| {
                visited += 1;
                match message {
                    Message::Turn(turn, cut) => {
                        turns.push(turn);
                        shortened += usize::from(cut);
                    }
                    Message::Blank => {}
                    Message::Unreadable => unreadable += 1,
                }
            })?;
        }
        turns.reverse();
        if unreadable > 0 || shortened > 0 {
            tracing::warn!(
                reason = "umcode_root_messages_cut",
                unreadable,
                shortened,
                read = visited
            );
        }
        let earlier = total.rows.saturating_sub(visited);
        turns.extend(gap_note(total.more.then_some(earlier), unreadable));
        return Ok(LoadedThreadTurns {
            turns,
            // The caller shows this as an exact number, so an uncounted rest is only in the note.
            truncated_earlier: if total.more { 0 } else { earlier },
            tree: None,
        });
    }
    Ok(LoadedThreadTurns::default())
}

fn gap_note(more_than: Option<usize>, unreadable: usize) -> Option<MigrationTurn> {
    let mut parts = Vec::new();
    if let Some(earlier) = more_than {
        parts.push(format!(
            "More than {earlier} earlier messages not imported."
        ));
    }
    if unreadable > 0 {
        let plural = if unreadable == 1 { "" } else { "s" };
        parts.push(format!(
            "{unreadable} message{plural} could not be read, so not imported."
        ));
    }
    (!parts.is_empty()).then(|| MigrationTurn {
        role: SYSTEM_ROLE.to_owned(),
        text: parts.join(" "),
        fully_scrubbed: true,
        created_at: None,
    })
}
