//! How `event_log` and `state_snapshots` bodies are stored, read back, refused and counted.

use prost::Message;

use super::super::codec::tests::logged;
use super::super::codec::{self, MAX_RAW_BYTES, MIN_ROW_BYTES, MIN_SNAPSHOT_BYTES};
use super::super::event_usage::LOGGED_BYTES;
use super::super::events::{EventPage, LoggedEvent, PAGE_BYTES, read_events};
use super::super::flush::persist_snapshot;
use super::super::open::load_state;
use super::savepoints::savepoint_store;
use super::*;
use crate::state::{AgentMeta, InternalState, NodeSpecMeta};
use crate::transcript::test_support::row;

const ENV: &str = "env-a";
const EPOCH: &str = "epoch-a";
const RAW: i64 = 0;
const ZSTD: i64 = 1;

const PROSE: &str = include_str!("../../../../../docs/architecture/02-backend-daemon.md");
const CODE: &str = include_str!("../tx.rs");
const SQL: &str = include_str!("../../../migrations/0001_initial.sql");

fn ledger(schema: i64) -> Connection {
    let mut sql = Connection::open_in_memory().expect("open");
    migrate_through(&mut sql, schema).expect("migrate");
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
        "INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, body, codec)
         VALUES (?1, ?2, ?3, ?4, 'transcript', 'a', ?5, ?6)",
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

/// An id of 32 hex digits, the same on every run.
fn id(kind: &str, n: usize) -> String {
    let half = |salt: &str| {
        crate::clock::digest_hex(&[kind.as_bytes(), &n.to_le_bytes(), salt.as_bytes()])
    };
    half("a") + &half("b")
}

/// The internal state of a daemon that runs `agents` agents.
fn internal(agents: usize) -> InternalState {
    let mut state = InternalState {
        sequence: agents as u64,
        ..Default::default()
    };
    let specs = pieces(PROSE, 200);
    for n in 0..agents {
        let agent = AgentMeta {
            mission_id: id("mission", n / 8),
            turn_id: id("turn", n),
            turn_generation: n as u64 % 5,
            ordinal: n as u64,
            last_context_tokens: 1_000 + 7_919 * n as u64 % 180_000,
            owned_files: vec![format!("daemon/kernel/src/part_{n}.rs")],
            ..Default::default()
        };
        state.agents.insert(id("agent", n), agent);
        let device = (id("device", n), id("credential", n) + &id("digest", n));
        state.device_credentials.extend([device]);
        let spec = NodeSpecMeta {
            spec: Some(specs[n % specs.len()].clone()),
            repo_id: id("repo", n % 3),
            ..Default::default()
        };
        state.node_specs.insert(id("node", n), spec);
    }
    state
}

/// `(typeof(body), codec, body)` of the one snapshot.
fn snapshot(sql: &Connection) -> (String, i64, Vec<u8>) {
    let read = "SELECT typeof(body), codec, CAST(body AS BLOB) FROM state_snapshots";
    sql.query_row(read, [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("one snapshot")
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
        assert!(scope.is_some());
        assert_eq!(*codec, expected);
        let raw = event.encoded_len() as i64;
        assert_eq!(*bytes < raw, expected == ZSTD, "{bytes} of {raw}");
    }
    store.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_page_ends_at_its_decoded_bytes_and_loses_no_event() {
    let sql = ledger(i64::MAX);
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
        migrate(&mut sql).expect("migrate");
        sql
    };
    for (cursor, (agents, kind, codec)) in
        (1..).zip([(2, "text", RAW), (200, "blob", ZSTD), (1, "text", RAW)])
    {
        let state = internal(agents);
        persist_snapshot(&open(), cursor, &state).expect("persist");
        let sql = open();
        let (stored_kind, stored_codec, body) = snapshot(&sql);
        assert_eq!((stored_kind.as_str(), stored_codec), (kind, codec));
        let json = serde_json::to_string(&state).expect("json");
        assert_eq!(json.len() >= MIN_SNAPSHOT_BYTES, codec == ZSTD);
        assert_eq!(body == json.as_bytes(), codec == RAW, "{agents} agents");
        assert!(load_state(&sql).expect("load").internal == state);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rows_of_schema_21_read_back_unchanged() {
    let mut sql = ledger(21);
    let event = said(1, &pieces(CODE, 4_000)[0]);
    let state = internal(200);
    let json = serde_json::to_string(&state).expect("json");
    sql.execute(
        "INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, body)
         VALUES (?1, ?2, 1, 'e', 'transcript', 'a', ?3)",
        params![ENV, EPOCH, event.encode_to_vec()],
    )
    .expect("event");
    sql.execute(
        "INSERT INTO state_snapshots (key, cursor, body) VALUES ('internal', 1, ?1)",
        [&json],
    )
    .expect("snapshot");
    migrate(&mut sql).expect("upgrade");
    let (kind, codec, body) = snapshot(&sql);
    assert_eq!((kind.as_str(), codec), ("text", RAW));
    assert!(body == json.as_bytes());
    assert!(load_state(&sql).expect("load").internal == state);
    let events = page(&sql, ENV, EPOCH, 0).expect("page");
    assert_eq!(events, [(1, event, None)]);
}

#[test]
fn a_corrupt_event_fails_the_read_by_name() {
    let raw = said(42, &pieces(CODE, 4_000)[0]).encode_to_vec();
    for (body, codec) in [(broken_frame(&raw), ZSTD), (raw.clone(), 2), (raw, ZSTD)] {
        let sql = ledger(i64::MAX);
        append(&sql, 41, &said(41, "fine").encode_to_vec(), RAW);
        append(&sql, 42, &body, codec);
        let reason = corrupt(page(&sql, ENV, EPOCH, 0));
        let named = format!("event 42: codec {codec}: ");
        assert!(reason.starts_with(&named), "{reason}");
    }
}

#[test]
fn a_corrupt_snapshot_fails_the_load_by_name() {
    let sql = ledger(i64::MAX);
    let state = internal(200);
    let raw = serde_json::to_vec(&state).expect("json");
    for (body, codec) in [(broken_frame(&raw), ZSTD), (raw.clone(), 2), (raw, ZSTD)] {
        persist_snapshot(&sql, 1, &state).expect("persist");
        sql.execute(
            "UPDATE state_snapshots SET body = ?1, codec = ?2",
            params![body, codec],
        )
        .expect("corrupt");
        let reason = corrupt(load_state(&sql));
        let named = format!("state snapshot internal: codec {codec}: ");
        assert!(reason.starts_with(&named), "{reason}");
    }
}

#[test]
fn a_mistyped_snapshot_is_refused_without_quoting_it() {
    const SENTINEL: &str = "hunter2-sentinel";
    let json = serde_json::to_string(&internal(200)).expect("json");
    let mistyped = json.replacen(
        "\"sequence\":200",
        &format!("\"sequence\":\"{SENTINEL}\""),
        1,
    );
    let quoted = serde_json::from_str::<InternalState>(&mistyped).expect_err("mistyped");
    assert!(quoted.to_string().contains(SENTINEL), "{quoted}");

    let sql = ledger(i64::MAX);
    persist_snapshot(&sql, 1, &internal(1)).expect("persist");
    let frame = codec::encode(mistyped.as_bytes(), 0).expect("encode");
    assert_eq!(frame.codec, ZSTD);
    let store = |body: &dyn rusqlite::ToSql, codec: i64| {
        let update = "UPDATE state_snapshots SET body = ?1, codec = ?2";
        sql.execute(update, params![body, codec]).expect("store");
    };
    for (kind, codec) in [("blob", ZSTD), ("text", RAW)] {
        match codec {
            ZSTD => store(&frame.body, codec),
            _ => store(&mistyped, codec),
        }
        assert_eq!(snapshot(&sql).0, kind);
        let mut reason = String::new();
        let log = logged(|| reason = corrupt(load_state(&sql)));
        let named = "state snapshot internal: malformed JSON (Data) at line 1 column ";
        assert!(reason.starts_with(named), "{reason}");
        assert_eq!(log.lines().count(), 1, "{log}");
        for part in [
            "WARN",
            "row=state snapshot internal",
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
fn a_realistic_snapshot_shrinks() {
    let sql = ledger(i64::MAX);
    for agents in [30, 120] {
        let state = internal(agents);
        assert!(agents <= pieces(PROSE, 200).len(), "a spec repeats");
        persist_snapshot(&sql, 1, &state).expect("persist");
        let raw = serde_json::to_vec(&state).expect("json").len();
        let kind = format!("state_snapshots {agents} agents");
        assert_saves(&kind, 50, raw, snapshot(&sql).2.len());
    }
}
