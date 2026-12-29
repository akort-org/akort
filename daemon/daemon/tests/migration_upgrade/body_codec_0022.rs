//! Rolling 0022 back leaves no compressed body behind.

use akort_daemon::storage::migrate_through;
use akort_daemon::v1;
use akort_daemon_kernel::storage::codec::{self, MIN_ROW_BYTES, MIN_SNAPSHOT_BYTES};
use prost::Message;
use rusqlite::types::Value;
use rusqlite::{Connection, params};

use super::peer_lane_support::{db, fresh_db};
use super::released::{CHECKSUMS, all_rows};
use super::rollbacks::{ROLLBACK_0020, ROLLBACK_0021, SCHEMA, rollback_0022};
use super::support::ENV;
use crate::common::*;

const TRANSCRIPTS: &str = "SELECT id, body FROM transcript_items ORDER BY id";
const EVENTS: &str =
    "SELECT event_id, body FROM event_log WHERE aggregate_id = 'a' ORDER BY cursor";
const SNAPSHOTS: &str = "SELECT key, body FROM state_snapshots ORDER BY key";
const LOGGED: &str = "SELECT logged_bytes FROM event_log_usage";
const RECOUNTED: &str =
    "SELECT SUM(octet_length(body)) + SUM(COALESCE(octet_length(scope), 0)) FROM event_log";

fn transcript(id: &str, ordinal: u64, text: String) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript".into(),
            id: id.into(),
            revision: 1,
            environment_id: ENV.into(),
        }),
        thread_id: "thread".into(),
        ordinal,
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            text,
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// `raw` as the daemon stores it; `compressed` is what the fixture relies on.
fn stored(raw: &[u8], min: usize, compressed: bool) -> (Vec<u8>, i64) {
    let encoded = codec::encode(raw, min).expect("encode");
    assert_eq!(encoded.codec, i64::from(compressed));
    (encoded.body.into_owned(), encoded.codec)
}

fn integer(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |row| row.get(0)).expect(sql)
}

#[tokio::test]
async fn rollback_0022_decodes_every_compressed_body() {
    let reference = TestDir::new("migration-0022-reference");
    let mut at_0021 = db(&reference);
    migrate_through(&mut at_0021, 21).expect("reference 0021 schema");

    let (dir, conn) = fresh_db("migration-0022-rollback");
    let long = "lorem ipsum ".repeat(200);
    let items = [
        transcript("transcript-a", 1, long.clone()),
        transcript("transcript-b", 2, "short".into()),
    ];
    let mut transcripts = Vec::new();
    for (item, compressed) in items.iter().zip([true, false]) {
        let (raw, id) = (item.encode_to_vec(), &item.r#ref.as_ref().expect("ref").id);
        let (body, codec) = stored(&raw, MIN_ROW_BYTES, compressed);
        conn.execute(
            "INSERT INTO transcript_items (id, thread_id, ordinal, body, codec, updated_cursor)
             VALUES (?1, 'thread', ?2, ?3, ?4, 1)",
            params![id, item.ordinal as i64, body, codec],
        )
        .expect("transcript");
        transcripts.push(vec![Value::from(id.clone()), raw.into()]);
    }

    let epoch: String = conn
        .query_row("SELECT stream_epoch FROM environment", [], |row| row.get(0))
        .expect("epoch");
    let head = integer(&conn, "SELECT COALESCE(MAX(cursor), 0) FROM event_log");
    let mut events = Vec::new();
    for (cursor, request, compressed) in [(head + 1, long, true), (head + 2, "r".into(), false)] {
        let event_id = format!("{epoch}:{cursor}");
        let raw = v1::Event {
            event_id: event_id.clone(),
            client_request_id: Some(request),
            ..Default::default()
        }
        .encode_to_vec();
        let (body, codec) = stored(&raw, MIN_ROW_BYTES, compressed);
        conn.execute(
            "INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, body, codec, scope)
             VALUES (?1, ?2, ?3, ?4, 'agents', 'a', ?5, ?6, x'')",
            params![ENV, epoch, cursor, event_id, body, codec],
        )
        .expect("event");
        events.push(vec![Value::from(event_id), raw.into()]);
    }
    conn.execute(
        &format!("UPDATE event_log_usage SET logged_bytes = ({RECOUNTED})"),
        [],
    )
    .expect("usage");
    let logged_compressed = integer(&conn, LOGGED);

    // Trailing spaces take the daemon's own snapshot past the threshold and leave its JSON valid.
    let json: String = conn
        .query_row(
            "SELECT body FROM state_snapshots WHERE key = 'internal'",
            [],
            |row| row.get(0),
        )
        .expect("the daemon's snapshot is raw TEXT");
    let json = json + &" ".repeat(MIN_SNAPSHOT_BYTES);
    let (body, codec) = stored(json.as_bytes(), MIN_SNAPSHOT_BYTES, true);
    conn.execute(
        "UPDATE state_snapshots SET body = ?1, codec = ?2 WHERE key = 'internal'",
        params![body, codec],
    )
    .expect("snapshot");
    conn.execute(
        "INSERT INTO state_snapshots (key, cursor, body, codec) VALUES ('other', 1, '{}', 0)",
        [],
    )
    .expect("raw snapshot");

    rollback_0022(&conn);
    assert_eq!(all_rows(&conn, SCHEMA), all_rows(&at_0021, SCHEMA));
    assert_eq!(all_rows(&conn, CHECKSUMS), all_rows(&at_0021, CHECKSUMS));
    assert_eq!(all_rows(&conn, TRANSCRIPTS), transcripts);
    assert_eq!(all_rows(&conn, EVENTS), events);
    let snapshots: [Vec<Value>; 2] = [
        vec!["internal".to_owned().into(), json.into()],
        vec!["other".to_owned().into(), "{}".to_owned().into()],
    ];
    assert_eq!(all_rows(&conn, SNAPSHOTS), snapshots, "raw TEXT again");
    let logged = integer(&conn, LOGGED);
    assert!(logged > logged_compressed, "raw bodies weigh more");
    assert_eq!(logged, integer(&conn, RECOUNTED));

    conn.execute_batch(ROLLBACK_0021).expect("0020 shape");
    conn.execute_batch(ROLLBACK_0020).expect("0019 shape");
    let moved = "SELECT id, body FROM entities WHERE kind = 'transcript' ORDER BY id";
    assert_eq!(all_rows(&conn, moved), transcripts, "raw in entities");
    drop(conn);

    let daemon = open_plain(&dir, ENV, clock());
    assert_eq!(daemon.transcript_rows("thread").expect("rows"), items);
    shutdown(daemon);
}
