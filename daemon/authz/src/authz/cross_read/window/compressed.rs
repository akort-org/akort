//! Rows stored as zstd frames select the same text as their raw twins, and a damaged frame is an error.

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use akort_proto::v1::transcript_read_bounds::Start;
use prost::Message;
use rusqlite::{Connection, params};

use super::comparison::bounds;
use super::reference::select_by_full_scan;
use super::{TranscriptWindow, select_transcript_window_sql_with_stats};
use crate::DaemonError;
use crate::authz::cross_read::groups::SelectStats;
use crate::storage::codec;
use crate::transcript::test_support::{ledger, row, seed};
use crate::transcript_work::{self, Work};

const THREAD: &str = "thread";
const PAGE_ROW: u64 = 3;

type Selected = Result<(TranscriptWindow, SelectStats), DaemonError>;

fn id(ordinal: u64) -> String {
    format!("transcript-att-{ordinal}")
}

/// Five rows of one attempt, large but for the middle one, whose ends a secret may cross.
fn attempt() -> Vec<v1::TranscriptItem> {
    let filler = "words of a long answer ".repeat(200);
    let texts = [
        filler.clone(),
        format!("{filler}akort-agent:tok-far:0123"),
        "4567".to_owned(),
        format!("89ab {filler}"),
        filler,
    ];
    let row_of = |(ordinal, text): (u64, String)| {
        let mut item = row(&id(ordinal), THREAD, ordinal);
        item.body = Some(Body::Text(v1::TextSegment {
            author_id: "agent".into(),
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
            text,
            ..Default::default()
        }));
        item
    };
    (1..).zip(texts).map(row_of).collect()
}

/// Stores the attempt; a body of at least `min` bytes becomes a frame.
fn stored(min: usize) -> Connection {
    let sql = ledger();
    for item in attempt() {
        seed(&sql, item.clone());
        let raw = item.encode_to_vec();
        let encoded = codec::encode(&raw, min).expect("encode");
        assert_eq!(encoded.codec, i64::from(raw.len() >= min), "{raw:?}");
        set_body(&sql, item.ordinal, encoded.codec, &encoded.body);
    }
    sql
}

fn set_body(sql: &Connection, ordinal: u64, codec: i64, body: &[u8]) {
    let update = "UPDATE transcript_items SET codec = ?2, body = ?3 WHERE id = ?1";
    let changed = sql.execute(update, params![id(ordinal), codec, body]);
    assert_eq!(changed.expect("store"), 1);
}

/// Breaks the frame of one row.
fn damage(sql: &Connection, ordinal: u64) {
    let query = "SELECT codec, body FROM transcript_items WHERE id = ?1";
    let (codec, mut body): (i64, Vec<u8>) = sql
        .query_row(query, [id(ordinal)], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("row");
    assert_eq!(codec, 1);
    *body.last_mut().expect("checksum") ^= 1;
    set_body(sql, ordinal, codec, &body);
}

fn assert_refused(selected: Selected, ordinal: u64) {
    match selected.map(|(window, _)| window.rows) {
        Err(DaemonError::Corrupt(reason)) => {
            assert!(reason.contains(&id(ordinal)), "{reason}");
        }
        other => panic!("row {ordinal} must be refused: {other:?}"),
    }
}

fn counted(select: impl FnOnce() -> Selected) -> (TranscriptWindow, usize, usize, Work) {
    transcript_work::reset();
    let (window, stats) = select().expect("select");
    let work = transcript_work::take();
    (window, stats.rows_decoded, stats.attempt_lookups, work)
}

fn assert_same(
    raw: (TranscriptWindow, usize, usize, Work),
    zstd: (TranscriptWindow, usize, usize, Work),
) -> TranscriptWindow {
    assert_eq!(zstd.0.rows, raw.0.rows);
    assert_eq!(zstd.0.groups, raw.0.groups);
    assert_eq!(zstd.0.newest, raw.0.newest);
    assert_eq!((zstd.1, zstd.2, zstd.3), (raw.1, raw.2, raw.3));
    zstd.0
}

/// The middle row alone, so both neighbours come from the attempt lookups.
fn middle() -> v1::TranscriptReadBounds {
    bounds(Some(Start::AfterOrdinal(PAGE_ROW - 1)), Some(1))
}

#[test]
fn attempt_lookups_read_frames_like_raw_rows() {
    let (raw, zstd) = (stored(usize::MAX), stored(codec::MIN_ROW_BYTES));
    let select = |sql: &Connection| {
        counted(|| select_transcript_window_sql_with_stats(sql, THREAD, &middle()))
    };
    let window = assert_same(select(&raw), select(&zstd));
    assert_eq!(window.groups.len(), 1);
    let group = &window.groups[0];
    let before = &group.before;
    assert!(before.ends_with("akort-agent:tok-far:0123"), "{before}");
    assert!(group.after.starts_with("89ab words"), "{}", group.after);
}

#[test]
fn attempt_lookups_refuse_a_damaged_frame_on_either_side() {
    for ordinal in [PAGE_ROW - 1, PAGE_ROW + 1] {
        let sql = stored(codec::MIN_ROW_BYTES);
        damage(&sql, ordinal);
        let selected = select_transcript_window_sql_with_stats(&sql, THREAD, &middle());
        assert_refused(selected, ordinal);
    }
}

#[test]
fn the_full_scan_reads_frames_like_raw_rows_and_refuses_a_damaged_one() {
    let (raw, zstd) = (stored(usize::MAX), stored(codec::MIN_ROW_BYTES));
    let starts = [None, Some(Start::Tail(4)), Some(Start::AfterOrdinal(2))];
    for start in starts {
        for max_items in [Some(1), None] {
            let bounds = bounds(start, max_items);
            let select = |sql: &Connection| counted(|| select_by_full_scan(sql, THREAD, &bounds));
            let window = assert_same(select(&raw), select(&zstd));
            assert!(!window.rows.is_empty());
            assert_eq!(window.newest, Some(5));
        }
    }
    damage(&zstd, 5);
    for start in starts {
        assert_refused(
            select_by_full_scan(&zstd, THREAD, &bounds(start, Some(1))),
            5,
        );
    }
}
