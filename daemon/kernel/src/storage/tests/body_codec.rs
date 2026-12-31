//! How `event_log` and `state_snapshots` bodies are stored, read back, refused and counted.

use prost::Message;

use super::super::codec::tests::logged;
use super::super::codec::{self, MAX_RAW_BYTES, MIN_ROW_BYTES, MIN_SNAPSHOT_BYTES};
use super::super::event_usage::LOGGED_BYTES;
use super::super::events::{EventPage, LoggedEvent, PAGE_BYTES, read_events};
use super::super::open::load_state;
use super::internal_rows::save;
use super::savepoints::savepoint_store;
use super::*;
use crate::state::{InternalState, NodeSpecMeta};
use crate::transcript::test_support::row;

const ENV: &str = "env-a";
const EPOCH: &str = "epoch-a";
const RAW: i64 = 0;
const ZSTD: i64 = 1;

const PROSE: &str = include_str!("../../../../../docs/architecture/02-backend-daemon.md");
const CODE: &str = include_str!("../tx.rs");
const SQL: &str = include_str!("../../../migrations/0001_init.sql");

fn ledger() -> Connection {
    let mut sql = Connection::open_in_memory().expect("open");
    migrate_schema(&mut sql).expect("migrate");
    sql
}

fn said(cursor: u64, text: &str) -> v1::Event {
    let mut item = row(&format!("item-{cursor}"), "thread-1", cursor);
    item.body = Some(v1::transcript_item::Body::Text(v1::TextSegment {
        author_id: "agent-1".into(),
        text: text.to_owned(),
        ..Default::default()
    }));
    v1::Event {
        event_id: format!("{EPOCH}:{cursor}"),
        change: Some(Change::TranscriptItem(item)),
        ..Default::default()
    }
}

fn append(sql: &Connection, cursor: u64, body: &[u8], codec: i64) {
    sql.execute(
        "INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, body, codec, scope, committed_at_ms)
         VALUES (?1, ?2, ?3, ?4, 'transcript', 'a', ?5, ?6, x'', 0)",
        params![ENV, EPOCH, cursor as i64, format!("{EPOCH}:{cursor}"), body, codec],
    )
    .expect("append");
}

fn page(
    sql: &Connection,
    env: &str,
    epoch: &str,
    after: u64,
) -> Result<Vec<LoggedEvent>, DaemonError> {
    match read_events(sql, env, epoch, after, 1 << 40, 512)? {
        EventPage::Events(events) => Ok(events),
        EventPage::Pruned { pruned_through } => panic!("pruned through {pruned_through}"),
    }
}

/// `text` in consecutive pieces of about `size` bytes.
fn pieces(text: &str, size: usize) -> Vec<String> {
    let mut pieces = vec![String::new()];
    for word in text.split_inclusive(char::is_whitespace) {
        if pieces.last().is_some_and(|piece| piece.len() >= size) {
            pieces.push(String::new());
        }
        pieces.last_mut().expect("a piece").push_str(word);
    }
    pieces
}

/// The row of the one entry of [`specified`].
const SPEC_ROW: &str = "node_specs/n";

/// A state with one node, whose spec is the first `count` pieces of the prose.
fn specified(count: usize) -> InternalState {
    let pieces = pieces(PROSE, 200);
    let spec = NodeSpecMeta {
        spec: Some(pieces[..count].concat()),
        ..Default::default()
    };
    InternalState {
        sequence: count as u64,
        node_specs: [("n".to_owned(), spec)].into(),
        ..Default::default()
    }
}

/// The JSON of [`SPEC_ROW`].
fn spec_json(state: &InternalState) -> String {
    serde_json::to_string(&state.node_specs["n"]).expect("json")
}

/// `(typeof(body), codec, body)` of [`SPEC_ROW`].
fn snapshot(sql: &Connection) -> (String, i64, Vec<u8>) {
    let read = "SELECT typeof(body), codec, CAST(body AS BLOB) FROM state_snapshots WHERE key = ?1";
    sql.query_row(read, [SPEC_ROW], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .expect("the spec row")
}

fn overwrite(sql: &Connection, body: &dyn rusqlite::ToSql, codec: i64) {
    let update = "UPDATE state_snapshots SET body = ?1, codec = ?2 WHERE key = ?3";
    let changed = sql.execute(update, params![body, codec, SPEC_ROW]);
    assert_eq!(changed.expect("overwrite"), 1);
}

fn corrupt<T>(read: Result<T, DaemonError>) -> String {
    match read {
        Err(DaemonError::Corrupt(reason)) => reason,
        Err(other) => panic!("not a corrupt row: {other:?}"),
        Ok(_) => panic!("a corrupt row was accepted"),
    }
}

/// A frame with its last checksum byte flipped.
fn broken_frame(raw: &[u8]) -> Vec<u8> {
    let stored = codec::encode(raw, 0).expect("encode");
    assert_eq!(stored.codec, ZSTD);
    let mut frame = stored.body.into_owned();
    *frame.last_mut().expect("a checksum") ^= 1;
    frame
}

/// Commits one transaction that emits `events` in order.
async fn emit(store: &Store, events: Vec<v1::Event>) {
    let run = store.run(|w| {
        w.internal(|tx| {
            for change in events.into_iter().filter_map(|event| event.change) {
                tx.emit(change);
            }
            Ok(())
        })
    });
    run.await.expect("run").expect("commit").expect("decided");
}

#[tokio::test]
async fn a_flush_compresses_large_events_and_counts_what_it_stores() {
    let (dir, store) = savepoint_store("codec-events");
    let texts = ["short".to_owned(), pieces(CODE, 4_000).swap_remove(1)];
    for text in &texts {
        emit(&store, vec![said(1, text)]).await;
    }
    let logged = store
        .read_sql_blocking(|sql| {
            let total = "SELECT logged_bytes FROM event_log_usage";
            let total: i64 = sql.query_row(total, [], |row| row.get(0))?;
            let sum = format!("SELECT SUM({LOGGED_BYTES}) FROM event_log");
            let sum: i64 = sql.query_row(&sum, [], |row| row.get(0))?;
            assert_eq!(total, sum, "running total against a recount");
            let mut stmt =
                sql.prepare("SELECT codec, octet_length(body) FROM event_log ORDER BY cursor")?;
            let stored: Vec<(i64, i64)> = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?;
            let stream = "SELECT environment_id, stream_epoch FROM environment";
            let (env, epoch): (String, String) =
                sql.query_row(stream, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let events = page(sql, &env, &epoch, 0)?;
            Ok(events.into_iter().zip(stored).collect::<Vec<_>>())
        })
        .expect("read");
    assert_eq!(logged.len(), 2);
    for ((((_, event, scope), (codec, bytes)), text), expected) in
        logged.iter().zip(&texts).zip([RAW, ZSTD])
    {
        let Some(Change::TranscriptItem(item)) = &event.change else {
            panic!("{event:?}")
        };
        let Some(v1::transcript_item::Body::Text(body)) = &item.body else {
            panic!("{item:?}")
        };
        assert_eq!(&body.text, text);
        assert_eq!(scope.thread_id.as_deref(), Some("thread-1"));
        assert_eq!(*codec, expected);
        let raw = event.encoded_len() as i64;
        assert_eq!(*bytes < raw, expected == ZSTD, "{bytes} of {raw}");
    }
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_page_ends_at_its_decoded_bytes_and_loses_no_event() {
    let sql = ledger();
    let sizes = [3 << 20, 3 << 20, 3 << 20, 9 << 20, 10, 3 << 20, 20];
    let mut expected = Vec::new();
    for (cursor, size) in (1..).zip(sizes) {
        let event = said(cursor, &"abcdefgh".repeat(size / 8));
        let raw = event.encode_to_vec();
        let stored = codec::encode(&raw, MIN_ROW_BYTES).expect("encode");
        let small = stored.body.len() < 4_096;
        assert_eq!(small, raw.len() <= MAX_RAW_BYTES, "{size} bytes");
        append(&sql, cursor, &stored.body, stored.codec);
        expected.push((cursor, event));
    }
    let (mut read, mut cursors, mut after) = (Vec::new(), Vec::new(), 0);
    loop {
        let events = page(&sql, ENV, EPOCH, after).expect("page");
        let Some((last, ..)) = events.last() else {
            break;
        };
        after = *last;
        let before_last = &events[..events.len() - 1];
        let held: usize = before_last.iter().map(|(_, e, _)| e.encoded_len()).sum();
        assert!(held < PAGE_BYTES, "{held} bytes before the last event");
        cursors.push(
            events
                .iter()
                .map(|(cursor, ..)| *cursor)
                .collect::<Vec<_>>(),
        );
        read.extend(events.into_iter().map(|(cursor, event, _)| (cursor, event)));
    }
    assert_eq!(cursors, [vec![1, 2, 3], vec![4], vec![5, 6, 7]]);
    assert!(read == expected, "an event changed");
}

#[test]
fn a_snapshot_turns_from_text_to_a_frame_and_back_across_reopens() {
    let dir = std::env::temp_dir().join(format!("akort-codec-snap-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let open = || {
        let mut sql = Connection::open(dir.join(DATABASE_FILE)).expect("open");
        migrate_schema(&mut sql).expect("migrate");
        sql
    };
    let mut before = InternalState::default();
    for (pieces, kind, codec) in [(2, "text", RAW), (120, "blob", ZSTD), (1, "text", RAW)] {
        let state = specified(pieces);
        save(&open(), &before, &state);
        let sql = open();
        let (stored_kind, stored_codec, body) = snapshot(&sql);
        assert_eq!((stored_kind.as_str(), stored_codec), (kind, codec));
        let json = spec_json(&state);
        assert_eq!(json.len() >= MIN_SNAPSHOT_BYTES, codec == ZSTD);
        assert_eq!(body == json.as_bytes(), codec == RAW, "{pieces} pieces");
        assert!(load_state(&sql).expect("load").internal == state);
        before = state;
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_corrupt_event_fails_the_read_by_name() {
    let raw = said(42, &pieces(CODE, 4_000)[0]).encode_to_vec();
    for (body, codec) in [(broken_frame(&raw), ZSTD), (raw.clone(), 2), (raw, ZSTD)] {
        let sql = ledger();
        append(&sql, 41, &said(41, "fine").encode_to_vec(), RAW);
        append(&sql, 42, &body, codec);
        let reason = corrupt(page(&sql, ENV, EPOCH, 0));
        let named = format!("event 42: codec {codec}: ");
        assert!(reason.starts_with(&named), "{reason}");
    }
}

#[test]
fn a_corrupt_snapshot_fails_the_load_by_name() {
    let sql = ledger();
    let state = specified(120);
    save(&sql, &InternalState::default(), &state);
    let raw = spec_json(&state).into_bytes();
    let mut trailing = codec::encode(&raw, 0).expect("encode").body.into_owned();
    trailing.extend_from_slice(b"xx");
    for (body, codec) in [
        (broken_frame(&raw), ZSTD),
        (trailing, ZSTD),
        (raw.clone(), 2),
        (raw.clone(), RAW),
        (raw, ZSTD),
    ] {
        overwrite(&sql, &body, codec);
        let reason = corrupt(load_state(&sql));
        let named = format!("state snapshot {SPEC_ROW}: codec {codec}: ");
        assert!(reason.starts_with(&named), "{reason}");
    }
}

#[test]
fn a_mistyped_snapshot_is_refused_without_quoting_it() {
    const SENTINEL: &str = "hunter2-sentinel";
    let state = specified(120);
    let mistyped = spec_json(&state).replacen(
        "\"planned_owned_files\":[]",
        &format!("\"planned_owned_files\":\"{SENTINEL}\""),
        1,
    );
    let quoted = serde_json::from_str::<NodeSpecMeta>(&mistyped).expect_err("mistyped");
    assert!(quoted.to_string().contains(SENTINEL), "{quoted}");

    let sql = ledger();
    save(&sql, &InternalState::default(), &state);
    let frame = codec::encode(mistyped.as_bytes(), 0).expect("encode");
    assert_eq!(frame.codec, ZSTD);
    for (kind, codec) in [("blob", ZSTD), ("text", RAW)] {
        match codec {
            ZSTD => overwrite(&sql, &frame.body, codec),
            _ => overwrite(&sql, &mistyped, codec),
        }
        assert_eq!(snapshot(&sql).0, kind);
        let mut reason = String::new();
        let log = logged(|| reason = corrupt(load_state(&sql)));
        let named = format!("state snapshot {SPEC_ROW}: malformed JSON (Data) at line 1 column ");
        assert!(reason.starts_with(&named), "{reason}");
        assert_eq!(log.lines().count(), 1, "{log}");
        for part in [
            "WARN",
            "row=state snapshot node_specs/n",
            "category=Data",
            "column=",
        ] {
            assert!(log.contains(part), "{part} in {log}");
        }
        assert!(!reason.contains(SENTINEL) && !log.contains(SENTINEL));
    }
}

#[tokio::test]
async fn pruning_a_mixed_log_keeps_the_total_equal_to_the_recount() {
    let (dir, store) = savepoint_store("codec-prune");
    let code = pieces(CODE, 3_000);
    for (n, code) in code.iter().enumerate().take(8) {
        let text = if n % 2 == 0 { "short" } else { code };
        emit(&store, vec![said(n as u64, text)]).await;
    }
    let usage = || {
        store
            .read_sql_blocking(|sql| {
                let read = format!(
                    "SELECT (SELECT logged_bytes FROM event_log_usage), SUM({LOGGED_BYTES}),
                     SUM(codec = 0), SUM(codec = 1) FROM event_log"
                );
                Ok(sql.query_row(&read, [], |row| {
                    Ok::<(i64, i64, i64, i64), _>((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                    ))
                })?)
            })
            .expect("usage")
    };
    let (total, sum, raw, zstd) = usage();
    assert_eq!((total, raw, zstd), (sum, 4, 4));
    let limits = PruneLimits {
        max_age_ms: i64::MAX,
        max_logged_bytes: 0,
        batch_rows: 3,
        batch_bytes: i64::MAX,
    };
    let mut left = total;
    for rows in [3, 3, 1] {
        let pruned = store.run(move |w| w.prune_events(&limits, 0));
        let batch = pruned.await.expect("run").expect("prune");
        assert_eq!(batch.oversize.rows, rows);
        left -= batch.oversize.bytes;
        let (total, sum, ..) = usage();
        assert_eq!((total, sum, batch.logged_bytes), (left, left, left));
    }
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Prints a table's ratio and asserts at least `floor` percent of the raw bytes are saved.
fn assert_saves(kind: &str, floor: usize, raw: usize, stored: usize) {
    let ratio = raw as f64 / stored as f64;
    println!("{kind}: {raw} raw, {stored} stored, {ratio:.2}x");
    assert!(
        stored * 100 <= raw * (100 - floor),
        "{kind}: {stored} of {raw}"
    );
}

#[tokio::test]
async fn realistic_events_shrink() {
    for (kind, text, size, floor) in [
        ("event_log prose 1 KB", PROSE, 1_000, 25),
        ("event_log prose 4 KB", PROSE, 4_000, 35),
        ("event_log code 4 KB", CODE, 4_000, 45),
        ("event_log code 16 KB", CODE, 16_000, 50),
        ("event_log sql 4 KB", SQL, 4_000, 50),
    ] {
        let (dir, store) = savepoint_store("codec-ratio");
        let texts = (1..).zip(pieces(text, size));
        emit(&store, texts.map(|(n, text)| said(n, &text)).collect()).await;
        let (raw, stored) = store
            .read_sql_blocking(|sql| {
                let mut stmt = sql.prepare("SELECT cursor, codec, body FROM event_log")?;
                let mut rows = stmt.query([])?;
                let (mut raw, mut stored) = (0, 0);
                while let Some(row) = rows.next()? {
                    let (cursor, body): (i64, Vec<u8>) = (row.get(0)?, row.get(2)?);
                    raw += codec::decode(&cursor, row.get(1)?, &body)?.len();
                    stored += body.len();
                }
                Ok((raw, stored))
            })
            .expect("read");
        assert!(raw > text.len(), "{kind}: {raw} bytes");
        assert_saves(kind, floor, raw, stored);
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_long_realistic_snapshot_row_shrinks() {
    let sql = ledger();
    let state = specified(120);
    save(&sql, &InternalState::default(), &state);
    let raw = spec_json(&state).len();
    assert_saves("state_snapshots spec", 40, raw, snapshot(&sql).2.len());
}
