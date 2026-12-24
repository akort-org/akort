// SPDX-License-Identifier: AGPL-3.0-only
//! Selects one transcript page and the rows around it that its redaction needs.

use akort_proto::MAX_TRANSCRIPT_READ_ITEMS;
use akort_proto::v1;
use akort_proto::v1::transcript_read_bounds::Start;
use prost::Message;

use super::MAX_AGENT_BEARER_LEN;
use super::groups::{
    Lookaround, RedactionGroup, SelectStats, Side, SpokenRow, group_needs_after,
    group_needs_before, group_rows, lookup_attempt_after, lookup_attempt_before,
};
use crate::DaemonError;
use crate::state::ref_id;
use crate::transcript::{Listed, Order, Transcripts};

#[doc(hidden)]
pub struct TranscriptWindow {
    pub(super) thread_id: String,
    pub(super) rows: Vec<v1::TranscriptItem>,
    pub(super) groups: Vec<RedactionGroup>,
    pub(super) newest: Option<u64>,
}

/// Selects one page and the text around it that its redaction needs, by index seeks on the pinned snapshot.
///
/// Deliberate exception to a bounded read: a run of empty rows of the edge row's own class is crossed whole, since a secret may continue behind it.
#[doc(hidden)]
pub fn select_transcript_window_sql(
    sql: &rusqlite::Connection,
    thread_id: &str,
    bounds: &v1::TranscriptReadBounds,
) -> Result<TranscriptWindow, DaemonError> {
    select_transcript_window_sql_with_stats(sql, thread_id, bounds).map(|(window, _)| window)
}

pub(super) fn select_transcript_window_sql_with_stats(
    sql: &rusqlite::Connection,
    thread_id: &str,
    bounds: &v1::TranscriptReadBounds,
) -> Result<(TranscriptWindow, SelectStats), DaemonError> {
    let transcripts = Transcripts::new(sql);
    let mut stats = SelectStats::default();
    let newest = transcripts.newest_ordinal(thread_id)?;
    let rows = page_rows(transcripts, thread_id, bounds, &mut stats)?;
    let mut grouping = group_rows(&rows);

    let mut longest_silence = 0;
    for (side, group, anchor) in &grouping.edges {
        let (edge, order) = match side {
            Side::Before => (&rows[0], Order::Descending),
            Side::After => (&rows[rows.len() - 1], Order::Ascending),
        };
        let mut around = Lookaround::new(*side, anchor);
        let from = (edge.ordinal, ref_id(&edge.r#ref));
        transcripts.walk_bodies(thread_id, from, order, &mut |body| {
            stats.rows_decoded += 1;
            crate::transcript_work::decoded();
            let row = SpokenRow::decode(body)?;
            Ok(around.visit(&row.class(), row.text()))
        })?;
        longest_silence = longest_silence.max(around.longest_silence);
        grouping.groups[*group].attach(*side, around.into_text());
    }
    if longest_silence > MAX_AGENT_BEARER_LEN {
        tracing::warn!(
            thread_id,
            run_length = longest_silence,
            "crossed a long run of empty rows beside a transcript page"
        );
    }

    if !grouping.attempts.is_empty() {
        let mut point_stmt =
            sql.prepare_cached("SELECT body FROM transcript_items WHERE id = ?1")?;
        for meta in grouping.attempts {
            let group = &mut grouping.groups[meta.group_idx];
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

    let window = TranscriptWindow {
        thread_id: thread_id.to_owned(),
        rows,
        groups: grouping.groups,
        newest,
    };
    Ok((window, stats))
}

/// The page's rows in `(ordinal, id)` order.
fn page_rows(
    transcripts: Transcripts<'_>,
    thread_id: &str,
    bounds: &v1::TranscriptReadBounds,
    stats: &mut SelectStats,
) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
    let max_items = bounds.max_items.unwrap_or(MAX_TRANSCRIPT_READ_ITEMS) as usize;
    let mut rows = match bounds.start {
        None => transcripts.page(Listed::Rows, thread_id, None, Order::Ascending, max_items)?,
        Some(Start::AfterOrdinal(after)) => {
            transcripts.past_ordinal(thread_id, after, max_items)?
        }
        Some(Start::Tail(tail)) => {
            let mut rows = transcripts.page(
                Listed::Rows,
                thread_id,
                None,
                Order::Descending,
                tail as usize,
            )?;
            rows.reverse();
            rows
        }
    };
    stats.rows_decoded += rows.len();
    rows.truncate(max_items);
    Ok(rows)
}

#[cfg(test)]
mod comparison;
#[cfg(test)]
mod reference;
#[cfg(test)]
mod silence;
#[cfg(test)]
mod tests;
