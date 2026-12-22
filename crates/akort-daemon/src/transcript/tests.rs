use std::collections::BTreeSet;

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use rusqlite::Connection;

use super::{ImportScope, Order, RowPosition, Seek, Transcripts};
use crate::error::{DaemonError, invalid};
use crate::import::{ImportedThreadScope, encode_imported_author};
use crate::staging::STAGED_BATCH_KIND;
use crate::state::transcript_index::tests::{Rng, row};
use crate::state::{DaemonState, ref_id};
use crate::storage::run_detached;

fn put(state: &mut DaemonState, item: v1::TranscriptItem) {
    state.tables.transcript.insert(ref_id(&item.r#ref), item);
}

fn sql() -> Connection {
    Connection::open_in_memory().expect("open")
}

fn text(author_id: &str, continuation: Option<(&str, &str)>) -> Option<Body> {
    Some(Body::Text(v1::TextSegment {
        author_id: author_id.into(),
        continuation_ref: continuation.map(|(kind, id)| v1::Ref {
            kind: kind.into(),
            id: id.into(),
            ..Default::default()
        }),
        ..Default::default()
    }))
}

fn marker(id: &str) -> Option<Body> {
    Some(Body::Marker(v1::MarkerNotice {
        marker_id: id.into(),
        ..Default::default()
    }))
}

fn position(item: &v1::TranscriptItem) -> RowPosition {
    RowPosition {
        thread_id: item.thread_id.clone(),
        ordinal: item.ordinal,
        id: ref_id(&item.r#ref),
    }
}

fn ids(rows: &[v1::TranscriptItem]) -> Vec<String> {
    rows.iter().map(|row| ref_id(&row.r#ref)).collect()
}

/// Four threads whose names order differently as page keys, with repeated ordinals; every third row is a marker.
fn crowd() -> DaemonState {
    let mut state = DaemonState::default();
    let mut rng = Rng(11);
    for n in 0..80 {
        let thread = ["t", "t-1", "t-1-a", "u"][rng.below(4) as usize];
        let mut item = row(&format!("i-{:03}", rng.below(1_000)), thread, rng.below(9));
        if n % 3 == 0 {
            item.body = marker(&format!("m-{n}"));
        }
        put(&mut state, item);
    }
    state
}

#[test]
fn seeks_visit_every_visible_row_once_in_either_order_at_any_step() {
    let (state, sql) = (crowd(), sql());
    let transcripts = Transcripts::new(&state, &sql);
    let visible = |thread: &str| thread != "t-1";
    let shown = |only: Option<&str>, row: &&v1::TranscriptItem| {
        visible(&row.thread_id) && only.is_none_or(|only| row.thread_id == only)
    };
    for only in [None, Some("t-1-a"), Some("t-1"), Some("missing")] {
        for order in [Order::Ascending, Order::Descending] {
            for limit in [1, 7, 500] {
                for markers in [false, true] {
                    let mut expected: Vec<_> = (state.tables.transcript.values())
                        .filter(|row| shown(only, row))
                        .filter(|row| !markers || matches!(row.body, Some(Body::Marker(_))))
                        .map(position)
                        .collect();
                    expected.sort();
                    if order == Order::Descending {
                        expected.reverse();
                    }
                    let mut found: Vec<RowPosition> = Vec::new();
                    loop {
                        let seek = Seek {
                            thread_id: only,
                            after: found.last(),
                            order,
                            limit,
                        };
                        let step = if markers {
                            let rows = transcripts.markers(&seek, &mut |id| visible(id));
                            rows.expect("markers").iter().map(position).collect()
                        } else {
                            transcripts
                                .positions(&seek, &mut |id| visible(id))
                                .expect("positions")
                        };
                        assert!(step.len() <= limit);
                        if step.is_empty() {
                            break;
                        }
                        found.extend(step);
                    }
                    assert_eq!(found, expected, "{only:?} {order:?} {limit} {markers}");
                }
            }
        }
    }
}

#[test]
fn a_position_in_another_thread_bounds_a_single_thread_seek() {
    let (state, sql) = (crowd(), sql());
    let transcripts = Transcripts::new(&state, &sql);
    let after = RowPosition {
        thread_id: "t-1".into(),
        ordinal: 4,
        id: String::new(),
    };
    let count = |thread_id, order| {
        let seek = Seek {
            thread_id: Some(thread_id),
            after: Some(&after),
            order,
            limit: 500,
        };
        let found = transcripts.positions(&seek, &mut |_| true);
        found.expect("positions").len() as u64
    };
    let len = |thread| transcripts.thread_len(thread).expect("len");
    assert_eq!(count("u", Order::Ascending), len("u"));
    assert_eq!(count("u", Order::Descending), 0);
    assert_eq!(count("t", Order::Ascending), 0);
    assert_eq!(count("t", Order::Descending), len("t"));
}

#[test]
fn thread_reads_follow_ordinal_then_id() {
    let mut state = DaemonState::default();
    for (id, ordinal, turn) in [
        ("d", 1, "one"),
        ("b", 2, "one"),
        ("a", 2, "two"),
        ("c", 5, "two"),
        ("z", u64::MAX, "three"),
    ] {
        let mut item = row(id, "t", ordinal);
        item.turn_id = turn.into();
        put(&mut state, item);
    }
    put(&mut state, row("other", "u", 3));
    let sql = sql();
    let transcripts = Transcripts::new(&state, &sql);
    let range = |ordinals| ids(&transcripts.thread_range("t", ordinals).expect("range"));
    assert_eq!(range(0..=u64::MAX), ["d", "a", "b", "c", "z"]);
    assert_eq!(range(2..=4), ["a", "b"]);
    assert_eq!(range(6..=u64::MAX), ["z"]);
    #[expect(
        clippy::reversed_empty_ranges,
        reason = "an empty range is a legal request"
    )]
    let reversed = 5..=2;
    assert!(range(reversed).is_empty());

    let page = |after: Option<(u64, &str)>, order, limit| {
        let after = after.map(|(ordinal, id)| (ordinal, id.to_owned()));
        ids(&transcripts
            .page("t", after.as_ref(), order, limit)
            .expect("page"))
    };
    assert_eq!(page(None, Order::Ascending, 2), ["d", "a"]);
    assert_eq!(page(Some((2, "a")), Order::Ascending, 2), ["b", "c"]);
    assert_eq!(page(None, Order::Descending, 2), ["z", "c"]);
    assert_eq!(page(Some((2, "b")), Order::Descending, 9), ["a", "d"]);

    assert_eq!(transcripts.max_ordinal("t").unwrap(), u64::MAX);
    assert_eq!(transcripts.max_ordinal("missing").unwrap(), 0);
    assert_eq!(ids(&transcripts.turn_rows("t", "two").unwrap()), ["a", "c"]);
    assert_eq!(transcripts.turn_ordinals("t", "one").unwrap(), Some((1, 2)));
    assert_eq!(transcripts.turn_ordinals("t", "four").unwrap(), None);
    assert_eq!(transcripts.turn_ordinals("u", "one").unwrap(), None);
    assert_eq!(transcripts.thread_item_ids("u").unwrap(), ["other"]);
    assert!(transcripts.contains("z").unwrap() && !transcripts.contains("y").unwrap());
    assert!(transcripts.get("y").unwrap().is_none());
}

#[test]
fn references_keep_staged_batches_apart_from_artifacts() {
    let mut state = DaemonState::default();
    let mut add = |id: &str, body: Option<Body>, attachments: Vec<v1::Attachment>| {
        let mut item = row(id, "t", 1);
        (item.body, item.attachments) = (body, attachments);
        put(&mut state, item);
    };
    let artifact = |id: &str| v1::Ref {
        kind: "artifact".into(),
        id: id.into(),
        ..Default::default()
    };
    add("text", text("a", Some(("artifact", "x"))), vec![]);
    add("staged", text("a", Some((STAGED_BATCH_KIND, "x"))), vec![]);
    let tool = v1::ToolSummary {
        detail_ref: Some(artifact("x")),
        ..Default::default()
    };
    add("tool", Some(Body::Tool(tool)), vec![]);
    let bare = v1::Attachment {
        id: "x".into(),
        ..Default::default()
    };
    let renamed = v1::Attachment {
        id: "x".into(),
        artifact: Some(artifact("y")),
        ..Default::default()
    };
    add("bare", None, vec![bare]);
    add("renamed", None, vec![renamed]);
    add("nameless", text("a", Some(("artifact", ""))), vec![]);
    put(&mut state, {
        let mut item = row("marked", "t", 2);
        item.body = marker("m-1");
        item
    });

    let sql = sql();
    let transcripts = Transcripts::new(&state, &sql);
    let linked = |id| ids(&transcripts.artifact_candidates(id).expect("candidates"));
    assert_eq!(linked("x"), ["bare", "text", "tool"]);
    assert_eq!(linked("y"), ["renamed"]);
    assert!(linked("").is_empty());
    let asked = BTreeSet::from(["x", "y", "z"]);
    let batches = transcripts.referenced_batches(&asked).expect("batches");
    assert_eq!(batches, BTreeSet::from(["x".to_owned()]));
    assert!(transcripts.has_marker("t", "m-1").unwrap());
    assert!(!transcripts.has_marker("u", "m-1").unwrap());
}

#[test]
fn an_import_scope_needs_every_row_to_agree() {
    let author = |import_id: &str, creator: &str, scrubbed| {
        encode_imported_author(&ImportedThreadScope {
            import_id: import_id.into(),
            creator: creator.into(),
            mission_id: None,
            scrubbed,
        })
    };
    let good = || text(&author("i", "a", true), None);
    let scope = |bodies: Vec<Option<Body>>| {
        let mut state = DaemonState::default();
        for (n, body) in bodies.into_iter().enumerate() {
            let mut item = row(&format!("r-{n}"), "import-i", n as u64);
            item.body = body;
            put(&mut state, item);
        }
        let sql = sql();
        let scope = Transcripts::new(&state, &sql).import_scope("import-i");
        scope.expect("scope")
    };
    assert_eq!(scope(vec![]), ImportScope::Empty);
    assert!(matches!(
        scope(vec![good(), good()]),
        ImportScope::Verified(scope) if scope.creator == "a"
    ));
    let other = || text(&author("i", "b", true), None);
    assert_eq!(scope(vec![good(), other()]), ImportScope::Hidden);
    for bad in [
        text(&author("i", "a", false), None),
        text(&author("j", "a", true), None),
        text("import:i", None),
        marker("m"),
        None,
    ] {
        assert_eq!(
            scope(vec![good(), bad.clone()]),
            ImportScope::Hidden,
            "{bad:?}"
        );
        assert_eq!(
            scope(vec![bad.clone(), good()]),
            ImportScope::Hidden,
            "{bad:?}"
        );
        assert_eq!(scope(vec![bad.clone()]), ImportScope::Hidden, "{bad:?}");
    }
}

#[test]
fn a_transaction_reads_its_own_rows_and_forgets_a_failed_savepoint() {
    let mut state = DaemonState::default();
    run_detached(&mut state, "env", chrono::Utc::now(), |tx| {
        tx.put(row("transcript-k-2", "t", 1));
        tx.put(row("transcript-k-10", "t", 2));
        let failed = tx.savepoint::<(), _>(|tx| {
            tx.put(row("transcript-k-11", "t", 3));
            tx.remove::<v1::TranscriptItem>("transcript-k-2");
            assert_eq!(tx.transcripts().max_ordinal("t")?, 3);
            assert_eq!(tx.transcripts().max_persisted_row("k")?, 11);
            Err(DaemonError::from(invalid()))
        });
        assert!(failed.expect("savepoint").is_err());
        let transcripts = tx.transcripts();
        assert_eq!(transcripts.max_ordinal("t").unwrap(), 2);
        assert_eq!(transcripts.max_persisted_row("k").unwrap(), 10);
        assert_eq!(transcripts.max_persisted_row("j").unwrap(), 0);
        assert_eq!(transcripts.thread_len("t").unwrap(), 2);
        Ok(())
    })
    .expect("detached")
    .expect("accepted");
}
