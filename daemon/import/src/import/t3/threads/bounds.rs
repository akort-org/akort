// SPDX-License-Identifier: AGPL-3.0-only
//! What one read may count, and the safe end of a text that was cut inside SQLite.

use std::cell::Cell;

use rusqlite::types::ValueRef;
use rusqlite::{Row, ToSql};

use super::super::reader::{Query, ReadError, Reader, warn_ids_too_long};
use crate::import::snapshots::clip_clean;
use crate::import::source::scrub_session_text;

/// No count reads further; a larger number is only known to be larger.
pub(in super::super) const MAX_COUNTED_ROWS: usize = 10_000;
pub(in super::super) const TITLE_BYTES: usize = 512;
const REDACTED: &str = "[redacted]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in super::super) struct Count {
    pub rows: usize,
    /// There are more rows than `rows`, which is then the limit and not the number.
    pub more: bool,
}

/// Counts the rows of `from`, a `FROM` clause with its filter, up to the limit.
pub(in super::super) fn count_rows(
    reader: &Reader<'_>,
    name: &'static str,
    from: &str,
    args: &[&dyn ToSql],
) -> Result<Count, ReadError> {
    // A COUNT over a subselect shows as a SCAN of that subselect, which the reader refuses.
    let sql = format!("SELECT 1 {from} LIMIT {}", MAX_COUNTED_ROWS + 1);
    let found = reader
        .content_rows(Query { name, sql: &sql }, args, |_| Ok(()))?
        .len();
    Ok(Count {
        rows: found.min(MAX_COUNTED_ROWS),
        more: found > MAX_COUNTED_ROWS,
    })
}

/// The first bytes of a text, one over `limit`, so a cut text can be told from one that just fits.
pub(in super::super) fn window_sql(text: &str, limit: usize) -> String {
    format!("substr(CAST({text} AS BLOB), 1, {})", limit + 1)
}

/// The whole text, or NULL when it is over `limit`.
pub(in super::super) fn whole_sql(text: &str, limit: usize) -> String {
    format!("CASE WHEN length(CAST({text} AS BLOB)) <= {limit} THEN CAST({text} AS TEXT) END")
}

pub(in super::super) struct Excerpt {
    pub text: String,
    pub cut: bool,
    /// False when the cut may have split a secret, which would hide it from the scrubber.
    pub whole_words: bool,
}

/// Ends a text read through `window_sql` at its last whole word.
pub(in super::super) fn excerpt(bytes: &[u8], limit: usize) -> Excerpt {
    let Some(next) = bytes.get(limit) else {
        return Excerpt {
            text: String::from_utf8_lossy(bytes).into_owned(),
            cut: false,
            whole_words: true,
        };
    };
    let mut head = &bytes[..limit];
    let mut whole_words = true;
    if !next.is_ascii_whitespace() {
        match head.iter().rposition(u8::is_ascii_whitespace) {
            Some(end) => head = &head[..end],
            None => whole_words = false,
        }
    }
    Excerpt {
        text: String::from_utf8_lossy(head).into_owned(),
        cut: true,
        whole_words,
    }
}

/// Counts what the rows of one query lost, so each query warns once.
#[derive(Default)]
pub(in super::super) struct Losses {
    long_names: Cell<usize>,
    redacted: Cell<usize>,
}

impl Losses {
    /// The text of a `window_sql` column up to a safe end, or a placeholder when it has none.
    pub fn text(
        &self,
        row: &Row<'_>,
        index: usize,
        limit: usize,
    ) -> rusqlite::Result<Option<String>> {
        let safe = self.safe(row, index, limit)?;
        Ok(safe.map(|text| text.unwrap_or_else(|| REDACTED.to_owned())))
    }

    /// Like `text`, but a title without a safe end is missing, so its caller names the row.
    pub fn title(&self, row: &Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
        Ok(self.safe(row, index, TITLE_BYTES)?.flatten())
    }

    fn safe(
        &self,
        row: &Row<'_>,
        index: usize,
        limit: usize,
    ) -> rusqlite::Result<Option<Option<String>>> {
        let bytes = match row.get_ref(index)? {
            ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes,
            ValueRef::Null | ValueRef::Integer(_) | ValueRef::Real(_) => return Ok(None),
        };
        let part = excerpt(bytes, limit);
        if !part.whole_words {
            self.redacted.set(self.redacted.get() + 1);
        }
        Ok(Some(part.whole_words.then_some(part.text)))
    }

    /// Reads the `id_too_long_sql` flag of names that were left out of a kept row.
    pub fn names(&self, row: &Row<'_>, index: usize) -> rusqlite::Result<()> {
        let long = usize::from(row.get::<_, bool>(index)?);
        self.long_names.set(self.long_names.get() + long);
        Ok(())
    }

    pub fn warn(&self, query: &'static str) {
        warn_ids_too_long(query, self.long_names.get());
        let count = self.redacted.get();
        if count > 0 {
            tracing::warn!(reason = "umcode_text_redacted", query, count);
        }
    }
}

/// One value for a line of text, scrubbed on its own, so a bad one does not cost the whole line.
pub(in super::super) fn shown(raw: &str, limit: usize) -> String {
    let scrubbed = scrub_session_text(raw);
    if scrubbed.fully_scrubbed {
        clip_clean(&scrubbed.text, limit)
    } else {
        REDACTED.to_owned()
    }
}
