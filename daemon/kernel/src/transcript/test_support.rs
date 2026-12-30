//! Seeding and whole-table reads for unit tests, so no test names where rows are stored.

#[cfg(test)]
use std::collections::BTreeSet;

use akort_proto::v1;
use rusqlite::Connection;

use crate::error::{DaemonError, Rejection};
use crate::state::{DaemonState, ref_id};
use crate::storage::{Tx, run_detached};

/// Deterministic xorshift generator.
#[doc(hidden)]
pub struct Rng(pub u64);

impl Rng {
    #[doc(hidden)]
    pub fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }
}

#[doc(hidden)]
pub fn row(id: &str, thread_id: &str, ordinal: u64) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: id.into(),
            revision: 1,
            environment_id: "env".into(),
        }),
        thread_id: thread_id.into(),
        ordinal,
        ..Default::default()
    }
}

/// An empty in-memory ledger at the shipped schema.
#[doc(hidden)]
pub fn ledger() -> Connection {
    let mut conn = Connection::open_in_memory().expect("open");
    crate::storage::migrate_through(&mut conn, i64::MAX).expect("migrate");
    conn
}

/// A ledger without the transcript tables, so every read of a row fails.
#[doc(hidden)]
pub fn broken_ledger() -> Connection {
    Connection::open_in_memory().expect("open")
}

/// Stores `item` outside any transaction, as a put would.
#[doc(hidden)]
pub fn seed(sql: &Connection, item: v1::TranscriptItem) {
    super::write::replace(sql, &ref_id(&item.r#ref), &item, 0).expect("seed a row");
}

/// Every row and reference exactly as stored: `(id, columns.., cursor)` and `(kind, ref, item)`.
#[cfg(test)]
pub(crate) type Stored = (
    Vec<(String, String, i64, String, String, String, i64)>,
    BTreeSet<(String, String, String)>,
);

/// Reads both tables whole, asserting they equal a recount from the stored bodies.
#[cfg(test)]
pub(crate) fn recounted(sql: &Connection) -> Stored {
    let mut stmt = sql
        .prepare(
            "SELECT id, body, codec, thread_id, ordinal, turn_id, marker_id, import_scope, updated_cursor
             FROM transcript_items ORDER BY id",
        )
        .expect("rows");
    let mut stored = stmt.query([]).expect("rows");
    type Row = (String, String, i64, String, String, String, i64);
    let columns = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Row> {
        Ok((
            row.get(0)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get(6)?,
            row.get(7)?,
            row.get(8)?,
        ))
    };
    let (mut rows, mut expected_refs) = (Vec::new(), BTreeSet::new());
    while let Some(read) = stored.next().expect("row") {
        let (_, body) = super::stored_body(read).expect("stored body");
        let row = columns(read).expect("columns");
        let item = super::decode(&body).expect("body");
        let columns = super::derived::Columns::of(&item).expect("columns");
        let expected = (
            ref_id(&item.r#ref),
            item.thread_id.clone(),
            columns.ordinal,
            item.turn_id.clone(),
            columns.marker_id.to_owned(),
            columns.import_scope.to_owned(),
            row.6,
        );
        assert_eq!(row, expected);
        for (role, id) in &columns.refs {
            expected_refs.insert((role.as_str().to_owned(), (*id).to_owned(), row.0.clone()));
        }
        rows.push(row);
    }
    let refs: BTreeSet<_> = sql
        .prepare("SELECT ref_kind, ref_id, item_id FROM transcript_refs")
        .expect("refs")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("refs")
        .collect::<Result<_, _>>()
        .expect("refs");
    assert_eq!(refs, expected_refs);
    (rows, refs)
}

#[doc(hidden)]
pub fn detached(
    state: &mut DaemonState,
    decide: impl FnOnce(&mut Tx) -> Result<(), Rejection>,
) -> Result<Result<(), Rejection>, DaemonError> {
    run_detached(state, "env", chrono::Utc::now(), decide)
}

#[doc(hidden)]
pub fn put_next(tx: &mut Tx, id: &str) -> u64 {
    let ordinal = tx.transcripts().max_ordinal("t").expect("newest") + 1;
    tx.put(row(id, "t", ordinal));
    ordinal
}
