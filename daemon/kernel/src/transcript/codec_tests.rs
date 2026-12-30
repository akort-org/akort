//! Transcript bodies stored raw and as zstd frames, through every read path and both upgrade shapes.

use std::ops::ControlFlow;

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use prost::Message;
use rusqlite::{Connection, params};

use super::test_support::{Rng, ledger, recounted, row, seed};
use super::{Listed, Order, Transcripts, write};
use crate::error::DaemonError;
use crate::state::ref_id;
use crate::storage::codec::{self, MIN_ROW_BYTES};
use crate::storage::migrate_through;

const RAW: i64 = 0;
const ZSTD: i64 = 1;

fn text(id: &str, ordinal: u64, text: &str) -> v1::TranscriptItem {
    let mut item = row(id, "t", ordinal);
    item.turn_id = "turn".into();
    item.body = Some(Body::Text(v1::TextSegment {
        author_id: "lead".into(),
        text: text.into(),
        ..Default::default()
    }));
    item
}

fn tool(id: &str, ordinal: u64, key: &str, summary: &str) -> v1::TranscriptItem {
    let mut item = row(id, "t", ordinal);
    item.turn_id = "turn".into();
    item.body = Some(Body::Tool(v1::ToolSummary {
        tool_key: key.into(),
        summary: summary.into(),
        detail_ref: Some(v1::Ref {
            kind: "artifact".into(),
            id: "x".into(),
            ..Default::default()
        }),
        ..Default::default()
    }));
    item
}

fn marker(id: &str, ordinal: u64, label: &str) -> v1::TranscriptItem {
    let mut item = row(id, "t", ordinal);
    item.turn_id = "turn".into();
    item.body = Some(Body::Marker(v1::MarkerNotice {
        marker_id: format!("m-{id}"),
        label: label.into(),
    }));
    item
}

fn stored(sql: &Connection, id: &str) -> (i64, Vec<u8>) {
    let statement = "SELECT codec, body FROM transcript_items WHERE id = ?1";
    sql.query_row(statement, [id], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("stored row")
}

type Read = Result<Vec<v1::TranscriptItem>, DaemonError>;

fn walk(transcripts: Transcripts<'_>, order: Order) -> Read {
    let from = match order {
        Order::Ascending => (0, String::new()),
        Order::Descending => (i64::MAX as u64, String::new()),
    };
    let mut seen = Vec::new();
    transcripts.walk_bodies("t", from, order, &mut |body| {
        seen.push(v1::TranscriptItem::decode(body)?);
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(seen)
}

/// Every way to read the bodies of thread `t`, whose first row is `id` at ordinal 1.
fn reads(sql: &Connection, id: &str) -> Vec<(String, Read)> {
    let transcripts = Transcripts::new(sql);
    let mut reads = vec![
        (
            "get".into(),
            transcripts.get(id).map(|row| row.into_iter().collect()),
        ),
        ("range".into(), transcripts.thread_range("t", 0..=u64::MAX)),
        ("turn".into(), transcripts.turn_rows("t", "turn")),
        ("past ordinal".into(), transcripts.past_ordinal("t", 0, 99)),
        ("artifact".into(), transcripts.artifact_candidates("x")),
    ];
    for order in [Order::Ascending, Order::Descending] {
        let edge = match order {
            Order::Ascending => (0, String::new()),
            Order::Descending => (99, String::new()),
        };
        for listed in [Listed::Rows, Listed::Markers] {
            for after in [None, Some(&edge)] {
                reads.push((
                    format!("page {listed:?} {order:?} {after:?}"),
                    transcripts.page(listed, "t", after, order, 99),
                ));
            }
        }
        reads.push((format!("walk {order:?}"), walk(transcripts, order)));
    }
    reads
}

#[test]
fn every_read_path_returns_raw_and_compressed_rows_as_written() {
    let sql = ledger();
    let long = PROSE.join("\n\n");
    let rows = [
        tool("a", 1, "shell", &long),
        marker("b", 2, &long),
        text("c", 3, &long),
        tool("d", 4, "shell", "ok"),
        marker("e", 5, "short"),
        text("f", 6, "short"),
    ];
    rows.iter().for_each(|item| seed(&sql, item.clone()));
    for (item, codec) in rows.iter().zip([ZSTD, ZSTD, ZSTD, RAW, RAW, RAW]) {
        let id = ref_id(&item.r#ref);
        let (held, body) = stored(&sql, &id);
        assert_eq!(held, codec, "{id}");
        assert_eq!(body == item.encode_to_vec(), codec == RAW, "{id}");
    }
    for (path, read) in reads(&sql, "a") {
        let mut read = read.expect(&path);
        read.sort_by_key(|item| item.ordinal);
        let expected: Vec<_> = (rows.iter())
            .filter(|item| match path.as_str() {
                "get" => item.ordinal == 1,
                "artifact" => matches!(item.body, Some(Body::Tool(_))),
                path if path.contains("Markers") => matches!(item.body, Some(Body::Marker(_))),
                _ => true,
            })
            .cloned()
            .collect();
        assert_eq!(read, expected, "{path}");
    }
    assert_eq!(recounted(&sql).0.len(), rows.len());
}

#[test]
fn a_rewrite_replaces_the_body_and_its_codec_together() {
    let sql = ledger();
    let long = PROSE.join("\n\n");
    for (body, codec) in [("short", RAW), (&long, ZSTD), ("short", RAW), (&long, ZSTD)] {
        let item = text("a", 1, body);
        seed(&sql, item.clone());
        assert_eq!(stored(&sql, "a").0, codec);
        let read = Transcripts::new(&sql).get("a").expect("read");
        assert_eq!(read, Some(item));
    }
}

#[test]
fn a_row_is_compressed_from_the_row_threshold_on() {
    let sql = ledger();
    let overhead = text("a", 1, &"x".repeat(200)).encoded_len() - 200;
    for (len, codec) in [(MIN_ROW_BYTES - 1, RAW), (MIN_ROW_BYTES, ZSTD)] {
        let item = text("a", 1, &"x".repeat(len - overhead));
        assert_eq!(item.encoded_len(), len);
        seed(&sql, item);
        assert_eq!(stored(&sql, "a").0, codec, "{len} bytes");
    }
}

#[test]
fn a_damaged_or_unknown_body_fails_every_read_and_names_its_row() {
    let sql = ledger();
    // A marker that also references the artifact is on every path.
    let mut item = marker("broken", 1, &PROSE.join("\n\n"));
    item.attachments = vec![v1::Attachment {
        id: "x".into(),
        ..Default::default()
    }];
    seed(&sql, item.clone());
    let (codec, frame) = stored(&sql, "broken");
    assert_eq!(codec, ZSTD);
    let mut flipped = frame.clone();
    let middle = flipped.len() / 2;
    flipped[middle] ^= 0xff;
    let raw = item.encode_to_vec();
    for (what, codec, body) in [
        ("truncated", ZSTD, &frame[..frame.len() - 1]),
        ("flipped", ZSTD, &flipped),
        ("two frames", ZSTD, &[&frame[..], &frame].concat()),
        ("empty", ZSTD, b""),
        ("raw bytes called a frame", ZSTD, &raw),
        ("unknown codec", 2, &frame),
        ("negative codec", -1, &raw),
    ] {
        let damage = "UPDATE transcript_items SET codec = ?1, body = ?2 WHERE id = 'broken'";
        let damaged = sql.execute(damage, params![codec, body]).expect("damage");
        assert_eq!(damaged, 1);
        for (path, read) in reads(&sql, "broken") {
            let error = read.expect_err(&format!("{what} through {path}"));
            assert!(matches!(error, DaemonError::Corrupt(_)), "{error:?}");
            let named = format!("transcript broken: codec {codec}: ");
            assert!(error.to_string().contains(&named), "{path}: {error}");
        }
    }
}

fn older(version: i64) -> Connection {
    let mut sql = Connection::open_in_memory().expect("open");
    migrate_through(&mut sql, version).expect("older schema");
    sql
}

/// Asserts the upgraded row kept its raw bytes, reads back, and is compressed by its next write.
fn assert_legacy(sql: &Connection, item: &v1::TranscriptItem) {
    let id = ref_id(&item.r#ref);
    assert_eq!(stored(sql, &id), (RAW, item.encode_to_vec()));
    let read = || Transcripts::new(sql).get(&id).expect("read");
    assert_eq!(read().as_ref(), Some(item));
    seed(sql, item.clone());
    assert_eq!(stored(sql, &id).0, ZSTD);
    assert_eq!(read().as_ref(), Some(item));
}

#[test]
fn a_large_row_from_before_the_transcript_table_upgrades_and_reads_back() {
    let mut sql = older(19);
    let item = tool("old", 1, "shell", &compiler_log(&mut Rng(5), 400));
    let insert =
        "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('transcript', 'old', ?1, 7)";
    sql.execute(insert, [item.encode_to_vec()]).expect("row");
    migrate_through(&mut sql, i64::MAX).expect("upgrade");
    assert_eq!(recounted(&sql).0[0].6, 7, "the cursor is kept");
    assert_legacy(&sql, &item);
}

#[test]
fn a_large_row_from_before_the_codec_column_upgrades_and_reads_back() {
    let mut sql = older(21);
    let item = tool("old", 1, "shell", &compiler_log(&mut Rng(6), 400));
    write::insert(&sql, "old", &item, &item.encode_to_vec(), 7, None).expect("row");
    migrate_through(&mut sql, i64::MAX).expect("upgrade");
    assert_legacy(&sql, &item);
}

/// Distinct assistant messages; none repeats another, so the ratio is not flattered.
const PROSE: [&str; 6] = [
    "I traced the hang to the retry loop in the outbox worker. When the peer closes the stream before acknowledging, the worker puts the message back at the head of the queue and wakes itself immediately, so one unreachable host keeps a core busy and starves every other destination.",
    "Two things need to change. First, a failed delivery should carry its own backoff instead of sharing the global one; second, the wake-up has to come from the timer, not from the push. I would rather not add a cap on attempts here, because the retention job already drops messages older than a week and a second limit would hide real outages.\n\nThe migration is small: one nullable column holding the next attempt time, and an index on it so that picking the next destination stays a seek.",
    "All 214 tests in the affected crates pass, and I ran the reconnect scenario by hand with the network cable pulled for ninety seconds. Memory stayed flat at about 41 MB. What I have not verified is behaviour on Windows, since the socket shutdown path differs there and I have no machine to try it on.",
    "Before you merge, please look at the change in `session.rs`. The old code treated an expired lease and a revoked lease the same way, which looked like a bug, yet three callers depend on it. I kept the behaviour, gave it a name, and left the decision to you:\n\n- keep it, and document that revocation is only noticed at the next renewal;\n- split the two cases, which means touching the approval flow as well;\n- drop leases entirely for local agents, where they buy us nothing.\n\nMy preference is the second option, though it is roughly a day of work.",
    "The benchmark numbers from this morning were misleading. The first run included the time needed to fill the page cache, so the \"improvement\" was mostly warm storage. After discarding the first three iterations and alternating the order, the new parser is 8% faster on small documents and indistinguishable on large ones.",
    "Yes, that is intentional. Deleting a project only hides its threads until the grace period ends; an owner can still restore it from settings. Once the sweep runs, the rows, their attachments and the search entries go in one transaction, so no half-deleted project can ever be listed.",
];

const CRATES: [&str; 16] = [
    "serde", "tokio", "hyper", "rustls", "prost", "tracing", "bytes", "regex", "syn", "libc",
    "mio", "indexmap", "tonic", "ring", "chrono", "uuid",
];

fn pick<'a>(rng: &mut Rng, from: &[&'a str]) -> &'a str {
    from[rng.below(from.len() as u64) as usize]
}

fn hex(rng: &mut Rng, len: usize) -> String {
    (0..len).map(|_| format!("{:x}", rng.below(16))).collect()
}

/// `lines` entries of a cargo build and test run.
fn compiler_log(rng: &mut Rng, lines: usize) -> String {
    let mut log = String::new();
    for _ in 0..lines {
        let (name, line, column) = (pick(rng, &CRATES), rng.below(900) + 1, rng.below(80) + 1);
        let entry = match rng.below(5) {
            0 | 1 => format!(
                "   Compiling {name} v{}.{}.{}\n",
                rng.below(3),
                rng.below(40),
                rng.below(220)
            ),
            2 => format!(
                "test {name}::tests::case_{} ... {}\n",
                hex(rng, 4),
                pick(rng, &["ok", "ok", "ok", "FAILED", "ignored"])
            ),
            3 => format!(
                "warning: unused variable: `{}`\n  --> crates/{name}/src/{}.rs:{line}:{column}\n   |\n{line} |     let {} = {}();\n   |\n",
                pick(rng, &["state", "cursor", "deadline", "peer"]),
                pick(rng, &["lib", "codec", "stream", "error"]),
                pick(rng, &["state", "cursor", "deadline", "peer"]),
                pick(rng, &["next", "open", "take", "load"]),
            ),
            _ => format!(
                "error[E0{}]: mismatched types\n  --> crates/{name}/src/lib.rs:{line}:{column}\n   = note: expected `{}`, found `{}`\n",
                rng.below(700) + 100,
                pick(rng, &["u64", "&str", "Vec<u8>", "Option<String>"]),
                pick(rng, &["i64", "String", "&[u8]", "()"]),
            ),
        };
        log.push_str(&entry);
    }
    log
}

/// `source` lines `from..to`, as this repository holds them.
fn excerpt(source: &str, from: usize, to: usize) -> Vec<&str> {
    source.lines().skip(from).take(to - from).collect()
}

/// A unified diff over real source lines.
fn diff(rng: &mut Rng, path: &str, lines: &[&str]) -> String {
    let (old, new) = (hex(rng, 8), hex(rng, 8));
    let mut diff = format!(
        "diff --git a/{path} b/{path}\nindex {old}..{new} 100644\n--- a/{path}\n+++ b/{path}\n"
    );
    for (n, hunk) in lines.chunks(14).enumerate() {
        let start = n * 40 + 1;
        diff.push_str(&format!("@@ -{start},11 +{start},12 @@\n"));
        for line in hunk {
            let mark = pick(rng, &[" ", " ", " ", "+", "-"]);
            diff.push_str(&format!("{mark}{line}\n"));
        }
    }
    diff
}

/// Rows as a live thread holds them: each with its own ids and time.
fn dressed(rng: &mut Rng, mut item: v1::TranscriptItem) -> v1::TranscriptItem {
    let reference = item.r#ref.as_mut().expect("ref");
    reference.id = format!("transcript-{}-{}", hex(rng, 32), item.ordinal);
    reference.environment_id = hex(rng, 32);
    item.thread_id = format!("thread-{}", hex(rng, 32));
    item.turn_id = format!("turn-{}", hex(rng, 32));
    item.occurred_at = Some(prost_types::Timestamp {
        seconds: 1_790_000_000 + rng.below(9_999_999) as i64,
        nanos: rng.below(1_000_000_000) as i32,
    });
    item
}

#[test]
fn realistic_payloads_shrink_by_kind() {
    let mut rng = Rng(0x9e37_79b9);
    let sources = [
        ("transcript/mod.rs", include_str!("mod.rs")),
        ("transcript/window.rs", include_str!("window.rs")),
        ("transcript/backfill.rs", include_str!("backfill.rs")),
        ("transcript/derived.rs", include_str!("derived.rs")),
    ];
    let mut prose: Vec<_> = PROSE.iter().map(|message| text("p", 1, message)).collect();
    prose.extend(PROSE.chunks(3).map(|part| text("p", 1, &part.join("\n\n"))));

    let mut calls = Vec::new();
    for (path, source) in sources {
        for (from, to) in [(0, 6), (20, 60)] {
            let call = serde_json::json!({
                "tool": "edit_file",
                "call_id": hex(&mut rng, 24),
                "input": {
                    "path": format!("/work/{path}"),
                    "old_string": excerpt(source, from, from + 3).join("\n"),
                    "new_string": excerpt(source, from, to).join("\n"),
                    "replace_all": false,
                },
            });
            calls.push(tool("c", 1, "edit_file", &call.to_string()));
        }
        let call = serde_json::json!({
            "tool": "shell",
            "call_id": hex(&mut rng, 24),
            "input": { "command": format!("rg -n 'fn ' {path} | head -40"), "timeout_ms": 120_000 },
        });
        calls.push(tool("c", 1, "shell", &call.to_string()));
    }
    let logs: Vec<_> = [10, 60, 300, 1500]
        .map(|lines| tool("l", 1, "shell", &compiler_log(&mut rng, lines)))
        .into();
    let diffs: Vec<_> = sources
        .map(|(path, source)| {
            let lines = excerpt(source, 0, 400);
            tool("d", 1, "shell", &diff(&mut rng, path, &lines))
        })
        .into();

    // Floors in tenths, under the measured ratios, so only a real regression crosses them.
    for (kind, items, floor) in [
        ("assistant prose", prose, 12),
        ("tool call JSON", calls, 14),
        ("compiler log", logs, 40),
        ("diff", diffs, 20),
    ] {
        let sql = ledger();
        let (mut raw, mut held) = (0, 0);
        let rows = items.len();
        for item in items {
            let item = dressed(&mut rng, item);
            let id = ref_id(&item.r#ref);
            seed(&sql, item.clone());
            let (codec, body) = stored(&sql, &id);
            let decoded = codec::decode(&id, codec, &body).expect("decode");
            assert_eq!(*decoded, item.encode_to_vec());
            assert_eq!(Transcripts::new(&sql).get(&id).expect("read"), Some(item));
            raw += decoded.len();
            held += body.len();
        }
        println!(
            "transcript_items {kind}: {rows} rows, {raw} raw bytes, {held} stored bytes, ratio {:.2}",
            raw as f64 / held as f64
        );
        assert!(raw * 10 >= held * floor, "{kind}: {raw} raw, {held} stored");
    }
}
