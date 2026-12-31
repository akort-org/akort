// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded per-thread message reads, shared by roots and child agents.

mod order;
mod source;
#[cfg(test)]
mod tests;

use rusqlite::Row;

use self::source::MessageSource;
#[cfg(test)]
pub(super) use self::source::message_sources;
pub(super) use self::source::{Chosen, choose_source, refuses_threads};

use super::raw::TurnShare;
use super::reader::{Query, Reader, messages_unreadable};
use super::schema::Schema;
use super::threads::bounds::{count_rows, excerpt};
use crate::error::{Rejection, invalid};
use crate::import::snapshots::{LoadedThreadTurns, MigrationTurn, scrubbed_turn};
use crate::import::source::{MAX_TURN_BYTES, clip};
use crate::import::umcode::SYSTEM_ROLE;

/// More system or streaming rows than this end the read of a thread.
pub(super) const MAX_HIDDEN_ROWS: usize = 1_000;

impl MessageSource {
    /// The newest messages within the share, walked by `sql`.
    fn newest(
        &self,
        sql: &str,
        reader: &Reader<'_>,
        thread_id: &str,
        share: &TurnShare,
    ) -> Result<Newest, Rejection> {
        let query = Query {
            name: self.name,
            sql,
        };
        let limit = share.turns.saturating_add(MAX_HIDDEN_ROWS + 1);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut out = Newest::default();
        let mut left = share.bytes;
        let mut hidden = 0;
        let mut stopped = false;
        let mut failed = None;
        reader
            .content_until(query, &[&thread_id, &limit], |row| {
                if !row.get::<_, bool>(1)? {
                    hidden += 1;
                    stopped = hidden > MAX_HIDDEN_ROWS;
                    return Ok(!stopped);
                }
                if out.visited == share.turns {
                    stopped = true;
                    return Ok(false);
                }
                // Read now, while the page of this row is cached, and not in a second pass.
                match self.read(reader, row.get(0)?) {
                    Err(rejection) => {
                        failed = Some(rejection);
                        return Ok(false);
                    }
                    Ok(Message::Turn(turn, _)) if turn.text.len() > left => {
                        out.full = true;
                        stopped = true;
                        return Ok(false);
                    }
                    Ok(Message::Turn(turn, cut)) => {
                        left -= turn.text.len();
                        out.turns.push((turn, cut));
                    }
                    Ok(Message::Blank) => {}
                    Ok(Message::Unreadable) => out.unreadable += 1,
                }
                out.visited += 1;
                Ok(true)
            })
            .map_err(messages_unreadable)?;
        if let Some(rejection) = failed {
            return Err(rejection);
        }
        let used = self.by_rowid && (stopped || out.visited + hidden > 0);
        let report = reader.report();
        report.lost(
            "umcode_message_order_by_rowid",
            Some(self.name),
            usize::from(used),
        );
        out.turns.reverse();
        if !stopped {
            return Ok(out);
        }
        let window_spent = usize::from(hidden > MAX_HIDDEN_ROWS);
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
        Ok(out)
    }

    fn read(&self, reader: &Reader<'_>, id: i64) -> Result<Message, Rejection> {
        let query = Query {
            name: self.name,
            sql: &self.message,
        };
        reader
            .content_one(query, &[&id], |row| self.message(row))
            .map_err(messages_unreadable)?
            .ok_or_else(invalid)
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

/// The newest messages within the share, from the table that the preview counted.
pub(super) fn newest_messages(
    reader: &Reader<'_>,
    schema: &Schema,
    thread_id: &str,
    turn_bytes: usize,
    share: &TurnShare,
) -> Result<Option<Newest>, Rejection> {
    let chosen = choose_source(reader, schema, thread_id, turn_bytes)?;
    chosen
        .map(|Chosen { source, newest, .. }| source.newest(&newest, reader, thread_id, share))
        .transpose()
}

enum Message {
    /// The scrubbed turn and whether its text was shortened.
    Turn(MigrationTurn, bool),
    Blank,
    /// Over the record limit, or not the expected JSON.
    Unreadable,
}

/// A scrubbed turn of at most `limit` bytes, and whether its text was shortened.
pub(in crate::import) fn bounded_turn(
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
        notices: Vec::new(),
        session: None,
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
