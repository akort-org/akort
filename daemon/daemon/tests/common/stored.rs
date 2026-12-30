//! Reads what the daemon's own database holds, whatever codec a `body` is stored with.

use std::path::Path;

use akort_daemon::AkortDaemon;
use akort_daemon::error::DaemonError;
use akort_daemon::storage::{EventPage, LoggedEvent, read_events};
use akort_daemon_kernel::storage::codec::{self, MIN_SNAPSHOT_BYTES};
use akort_daemon_kernel::storage::with_coherent_snapshot;
use rusqlite::{Connection, OpenFlags, params};

/// The tables with a `codec` column, and what names one of their rows.
pub const ENCODED: [(&str, &str); 3] = [
    ("event_log", "cursor"),
    ("state_snapshots", "key"),
    ("transcript_items", "id"),
];

/// How far a snapshot a trigger matches as text stays below the size that is compressed.
const SNAPSHOT_SLACK: i64 = 2 * 1024;

pub fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Rows of the database at `path` that hold `needle`, as stored or inside a compressed body.
pub fn rows_holding(path: &Path, needle: &str) -> i64 {
    let conn =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("open ledger");
    raw_rows_holding(&conn, needle)
        + compressed_rows_holding(&conn, needle).expect("every compressed body decodes")
}

/// Rows whose stored bytes hold `needle`.
pub fn raw_rows_holding(conn: &Connection, needle: &str) -> i64 {
    conn.query_row(
        "SELECT (SELECT COUNT(*) FROM receipts WHERE instr(request, ?1) > 0 OR instr(receipt, ?1) > 0)
              + (SELECT COUNT(*) FROM event_log WHERE instr(CAST(body AS BLOB), ?1) > 0)
              + (SELECT COUNT(*) FROM entities WHERE instr(body, ?1) > 0)
              + (SELECT COUNT(*) FROM state_snapshots WHERE instr(CAST(body AS BLOB), ?1) > 0)
              + (SELECT COUNT(*) FROM transcript_items WHERE instr(CAST(body AS BLOB), ?1) > 0)",
        [needle.as_bytes()],
        |row| row.get(0),
    )
    .expect("raw scan")
}

/// Rows that hold `needle` only once their body is decoded.
pub fn compressed_rows_holding(conn: &Connection, needle: &str) -> Result<i64, DaemonError> {
    let mut found = 0;
    for (table, key) in ENCODED {
        let mut stmt = conn.prepare(&format!(
            "SELECT CAST({key} AS TEXT), codec, CAST(body AS BLOB) FROM {table} WHERE codec <> 0"
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let (key, codec, stored): (String, i64, Vec<u8>) =
                (row.get(0)?, row.get(1)?, row.get(2)?);
            let body = codec::decode(&format_args!("{table} {key}"), codec, &stored)?;
            let needle = needle.as_bytes();
            found += i64::from(contains(&body, needle) && !contains(&stored, needle));
        }
    }
    Ok(found)
}

/// Rewrites the one stored snapshot through `edit`, as the uncompressed text an older daemon wrote.
pub fn edit_snapshot(conn: &Connection, edit: impl FnOnce(&mut serde_json::Value)) {
    let (key, codec, stored): (String, i64, Vec<u8>) = conn
        .query_row(
            "SELECT key, codec, CAST(body AS BLOB) FROM state_snapshots",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read snapshot");
    let body = codec::decode(&"the snapshot", codec, &stored).expect("snapshot decodes");
    let mut state = serde_json::from_slice(&body).expect("parse snapshot");
    edit(&mut state);
    let changed = conn.execute(
        "UPDATE state_snapshots SET body = ?2, codec = 0 WHERE key = ?1",
        params![key, state.to_string()],
    );
    assert_eq!(changed.expect("write snapshot"), 1);
}

/// A trigger that matches the snapshot's text would silently never fire on a compressed one.
pub fn assert_snapshot_is_text(conn: &Connection) {
    let (kind, codec, len): (String, i64, i64) = conn
        .query_row(
            "SELECT typeof(body), codec, octet_length(body) FROM state_snapshots",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read snapshot");
    assert_eq!((kind.as_str(), codec), ("text", 0), "{len} bytes");
    assert!(
        len + SNAPSHOT_SLACK < MIN_SNAPSHOT_BYTES as i64,
        "{len} bytes: the next write may compress it"
    );
}

/// Every logged event, over as many pages as they take.
pub async fn all_events(daemon: &AkortDaemon, limit: usize) -> Vec<LoggedEvent> {
    let env = daemon.environment_id().to_owned();
    let epoch = daemon.stream_epoch().to_owned();
    daemon
        .query_ledger(move |conn| {
            with_coherent_snapshot(conn, |conn| {
                let mut events: Vec<LoggedEvent> = Vec::new();
                loop {
                    let after = events.last().map_or(0, |(cursor, ..)| *cursor);
                    match read_events(conn, &env, &epoch, after, u64::MAX >> 1, limit)? {
                        EventPage::Events(page) if page.is_empty() => return Ok(events),
                        EventPage::Events(page) => events.extend(page),
                        pruned => panic!("nothing was pruned: {pruned:?}"),
                    }
                }
            })
        })
        .await
        .expect("read events")
}
