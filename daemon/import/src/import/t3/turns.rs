// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded per-thread message reads, shared by roots and child agents.

use rusqlite::Row;

use super::raw::TurnShare;
use super::reader::{Query, Reader, messages_unreadable};
use super::schema::Schema;
use super::threads::bounds::{count_rows, excerpt, whole_sql, window_sql};
use super::threads::sql::{is_object_sql, payload_text};
use crate::error::Rejection;
use crate::import::snapshots::{LoadedThreadTurns, MAX_RECORD_BYTES, MigrationTurn, scrubbed_turn};
use crate::import::source::{MAX_TURN_BYTES, clip};
use crate::import::umcode::SYSTEM_ROLE;

/// More system or streaming rows than this end the read of a thread.
pub(super) const MAX_HIDDEN_ROWS: usize = 1_000;

/// True for a settled user or assistant message; any other row is hidden.
pub(super) fn visible_sql(schema: &Schema, table: &str, streaming: &str) -> String {
    let settled = if schema.has(table, streaming) {
        format!(" AND COALESCE({streaming}, 0) = 0")
    } else {
        String::new()
    };
    format!("CASE WHEN lower(role) IN ('user', 'assistant'){settled} THEN 1 ELSE 0 END")
}

/// One message table.
pub(super) struct MessageSource {
    pub name: &'static str,
    /// Every row of a thread, hidden ones too, so an index alone can count them.
    pub from: String,
    /// Visible flag, role, time and text, newest first; a hidden or unreadable message has no text.
    pub newest: String,
    /// The visible flag alone, in the same order; `?3` rows are skipped through the index.
    pub flags: String,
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
        let visible = visible_sql(schema, table, streaming);
        let from = format!("FROM {table} WHERE thread_id = ?1");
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
        let order = format!("ORDER BY {by_time}{tie_break} LIMIT ?2");
        MessageSource {
            name,
            flags: format!("SELECT {visible} {from} {order} OFFSET ?3"),
            newest: format!(
                "SELECT {visible}, lower(role), {created}, CASE WHEN {visible} THEN {text} END
                 {from} {order}",
                created = whole_sql(&schema.text(table, "created_at"), 64),
            ),
            from,
            turn_bytes,
        }
    })
    .collect()
}

impl MessageSource {
    /// The newest messages within the share, or `None` when the whole thread has no visible one.
    fn newest(
        &self,
        reader: &Reader<'_>,
        thread_id: &str,
        share: &TurnShare,
    ) -> Result<Option<Newest>, Rejection> {
        let mut out = Newest::default();
        let mut left = share.bytes;
        let mut hidden = 0;
        let mut stopped = false;
        let query = Query {
            name: self.name,
            sql: &self.newest,
        };
        let limit = share.turns.saturating_add(MAX_HIDDEN_ROWS + 1);
        // No row is stepped to past the last turn, because that would load its text.
        let limit = if share.turns == 0 { 0 } else { sql_int(limit) };
        reader
            .content_until(query, &[&thread_id, &limit], |row| {
                if !row.get::<_, bool>(0)? {
                    hidden += 1;
                    stopped = hidden > MAX_HIDDEN_ROWS;
                    return Ok(!stopped);
                }
                match self.message(row)? {
                    Message::Turn(turn, _) if turn.text.len() > left => {
                        out.full = true;
                        stopped = true;
                        return Ok(false);
                    }
                    Message::Turn(turn, cut) => {
                        left -= turn.text.len();
                        out.turns.push((turn, cut));
                    }
                    Message::Blank => {}
                    Message::Unreadable => out.unreadable += 1,
                }
                out.visited += 1;
                Ok(out.visited < share.turns)
            })
            .map_err(messages_unreadable)?;
        out.turns.reverse();
        if !stopped && out.visited == share.turns {
            stopped = self.has_older(reader, thread_id, out.visited, &mut hidden)?;
        }
        if !stopped {
            return Ok((out.visited > 0).then_some(out));
        }
        let window_spent = usize::from(hidden > MAX_HIDDEN_ROWS);
        let report = reader.report();
        report.lost(
            "umcode_hidden_messages_window",
            Some(self.name),
            window_spent,
        );
        // Like the preview count, this may include older system or streaming rows.
        let count = count_rows(reader, self.name, &self.from, &[&thread_id])
            .map_err(messages_unreadable)?;
        out.earlier = count.rows.saturating_sub(out.visited + hidden).max(1);
        out.more = count.more;
        Ok(Some(out))
    }

    /// Whether a visible message follows the rows already read, or the hidden rows used up the window.
    fn has_older(
        &self,
        reader: &Reader<'_>,
        thread_id: &str,
        visited: usize,
        hidden: &mut usize,
    ) -> Result<bool, Rejection> {
        let query = Query {
            name: self.name,
            sql: &self.flags,
        };
        let window = sql_int(MAX_HIDDEN_ROWS + 1 - *hidden);
        let read = sql_int(visited + *hidden);
        let mut visible = false;
        reader
            .content_until(query, &[&thread_id, &window, &read], |row| {
                visible = row.get(0)?;
                *hidden += usize::from(!visible);
                Ok(!visible)
            })
            .map_err(messages_unreadable)?;
        Ok(visible || *hidden > MAX_HIDDEN_ROWS)
    }

    fn message(&self, row: &Row<'_>) -> rusqlite::Result<Message> {
        let Some(bytes) = row.get::<_, Option<Vec<u8>>>(3)? else {
            return Ok(Message::Unreadable);
        };
        let (turn, cut) = bounded_turn(
            &row.get::<_, String>(1)?,
            &bytes,
            row.get(2)?,
            self.turn_bytes,
        );
        Ok(turn.map_or(Message::Blank, |turn| Message::Turn(turn, cut)))
    }
}

fn sql_int(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// The newest messages of a thread and what is known about the older ones.
#[derive(Default)]
pub(super) struct Newest {
    /// Oldest first, each with whether its text was shortened.
    pub turns: Vec<(MigrationTurn, bool)>,
    /// Visible messages read, with the blank and unreadable ones.
    pub visited: usize,
    pub unreadable: usize,
    pub earlier: usize,
    /// There are more messages than were counted, so `earlier` is only a lower bound.
    pub more: bool,
    /// The next message did not fit in the bytes of the share.
    full: bool,
}

/// The newest messages within the share, from the first table that has any.
pub(super) fn newest_messages(
    reader: &Reader<'_>,
    schema: &Schema,
    thread_id: &str,
    turn_bytes: usize,
    share: &TurnShare,
) -> Result<Option<Newest>, Rejection> {
    for source in message_sources(schema, turn_bytes) {
        let newest = source.newest(reader, thread_id, share)?;
        if newest.is_some() {
            return Ok(newest);
        }
    }
    Ok(None)
}

enum Message {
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

/// The newest messages within the share, oldest first; a system turn follows when some were unreadable or too many to count.
pub(super) fn load_one_thread(
    reader: &Reader<'_>,
    schema: &Schema,
    thread_id: &str,
    share: &TurnShare,
) -> Result<LoadedThreadTurns, Rejection> {
    let Some(newest) = newest_messages(reader, schema, thread_id, MAX_TURN_BYTES, share)? else {
        return Ok(LoadedThreadTurns::default());
    };
    let Newest {
        visited,
        unreadable,
        earlier,
        more,
        ..
    } = newest;
    let shortened = newest.turns.iter().filter(|(_, cut)| *cut).count();
    let report = reader.report();
    report.root_messages(unreadable, shortened, visited);
    report.lost("umcode_root_bytes_capped", None, usize::from(newest.full));
    const CAPPED: &str = "umcode_root_messages_capped";
    let total = visited + earlier;
    if more {
        report.cut_at_least(CAPPED, None, total + 1, visited);
    } else {
        report.cut(CAPPED, None, total, visited);
    }
    let mut turns: Vec<_> = newest.turns.into_iter().map(|(turn, _)| turn).collect();
    turns.extend(gap_note(more.then_some(earlier), unreadable));
    Ok(LoadedThreadTurns {
        turns,
        // The caller shows this as an exact number, so an uncounted rest is only in the note.
        truncated_earlier: if more { 0 } else { earlier },
        tree: None,
        snapshot: None,
    })
}

/// What a root without a tree says about messages left out by its share.
pub(super) fn earlier_note(earlier: usize) -> Option<MigrationTurn> {
    let plural = if earlier == 1 { "" } else { "s" };
    let text = format!("{earlier} earlier message{plural} not imported.");
    (earlier > 0).then(|| system_turn(text))
}

fn system_turn(text: String) -> MigrationTurn {
    MigrationTurn {
        role: SYSTEM_ROLE.to_owned(),
        text,
        fully_scrubbed: true,
        created_at: None,
    }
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
    (!parts.is_empty()).then(|| system_turn(parts.join(" ")))
}
