use std::collections::{BTreeMap, BTreeSet};

use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use rusqlite::Connection;

use super::test_support::{Rng, broken_ledger, ledger, row, seed};
use super::{ImportScope, Listed, Order, ThreadKey, Transcripts};
use crate::error::DaemonError;
use crate::import_scope::{ImportedThreadScope, encode_imported_author};
use crate::staging::STAGED_BATCH_KIND;
use crate::state::ref_id;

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

fn key(item: &v1::TranscriptItem) -> ThreadKey {
    (item.ordinal, ref_id(&item.r#ref))
}

fn ids(rows: &[v1::TranscriptItem]) -> Vec<String> {
    rows.iter().map(|row| ref_id(&row.r#ref)).collect()
}

/// Four threads whose names order differently as page keys, with repeated ordinals; every third row is a marker.
fn crowd() -> (BTreeMap<String, v1::TranscriptItem>, Connection) {
    let (mut model, sql) = (BTreeMap::new(), ledger());
    let mut rng = Rng(11);
    for n in 0..80 {
        let thread = ["t", "t-1", "t-1-a", "u"][rng.below(4) as usize];
        let mut item = row(&format!("i-{:03}", rng.below(1_000)), thread, rng.below(9));
        if n % 3 == 0 {
            item.body = marker(&format!("m-{n}"));
        }
        model.insert(ref_id(&item.r#ref), item.clone());
        seed(&sql, item);
    }
    (model, sql)
}

/// Follows `step` from the thread's edge until it returns nothing.
fn drain(
    limit: usize,
    step: impl Fn(Option<&ThreadKey>) -> Result<Vec<ThreadKey>, DaemonError>,
) -> Vec<ThreadKey> {
    let mut found = Vec::new();
    loop {
        let next = step(found.last()).expect("step");
        assert!(next.len() <= limit);
        if next.is_empty() {
            return found;
        }
        found.extend(next);
    }
}

#[test]
fn pages_visit_every_listed_row_of_a_thread_once_in_either_order_at_any_size() {
    let (model, sql) = crowd();
    let transcripts = Transcripts::new(&sql);
    for listed in [Listed::Rows, Listed::Markers] {
        let shown: Vec<_> = (model.values())
            .filter(|row| listed == Listed::Rows || matches!(row.body, Some(Body::Marker(_))))
            .collect();
        let mut holders: BTreeSet<_> = shown.iter().map(|row| row.thread_id.clone()).collect();
        holders.remove("t-1");
        let mut asked = Vec::new();
        let mut visible = |thread: &str| {
            asked.push(thread.to_owned());
            thread != "t-1"
        };
        let threads = transcripts.threads(listed, &mut visible).expect("threads");
        assert_eq!(threads, Vec::from_iter(holders));
        assert_eq!(asked, ["t", "t-1", "t-1-a", "u"], "each thread once");

        for thread in ["t", "t-1", "t-1-a", "u", "missing"] {
            let mut expected: Vec<_> = (shown.iter())
                .filter(|row| row.thread_id == thread)
                .map(|row| key(row))
                .collect();
            expected.sort();
            let len = transcripts.len(listed, thread).expect("len");
            assert_eq!(len, expected.len() as u64);
            for order in [Order::Ascending, Order::Descending] {
                for limit in [1, 7, 500] {
                    let page = |after: Option<&ThreadKey>| {
                        let rows = transcripts.page(listed, thread, after, order, limit)?;
                        Ok(rows.iter().map(key).collect())
                    };
                    assert_eq!(drain(limit, page), expected, "{thread} {order:?} {limit}");
                    if listed == Listed::Rows {
                        let positions = |after: Option<&ThreadKey>| {
                            transcripts.positions(thread, after, order, limit)
                        };
                        assert_eq!(drain(limit, positions), expected);
                    }
                }
                expected.reverse();
            }
        }
    }
}

#[test]
fn thread_reads_follow_ordinal_then_id() {
    const TOP: u64 = i64::MAX as u64;
    let sql = ledger();
    for (id, ordinal, turn) in [
        ("d", 1, "one"),
        ("b", 2, "one"),
        ("a", 2, "two"),
        ("c", 5, "two"),
        ("z", TOP, "three"),
    ] {
        let mut item = row(id, "t", ordinal);
        item.turn_id = turn.into();
        seed(&sql, item);
    }
    seed(&sql, row("other", "u", 3));
    let transcripts = Transcripts::new(&sql);
    let range = |ordinals| ids(&transcripts.thread_range("t", ordinals).expect("range"));
    assert_eq!(range(0..=u64::MAX), ["d", "a", "b", "c", "z"]);
    assert_eq!(range(2..=4), ["a", "b"]);
    assert_eq!(range(6..=u64::MAX), ["z"]);
    assert!(range(TOP + 1..=u64::MAX).is_empty());
    #[expect(
        clippy::reversed_empty_ranges,
        reason = "an empty range is a legal request"
    )]
    let reversed = 5..=2;
    assert!(range(reversed).is_empty());

    let page = |after: Option<(u64, &str)>, order, limit| {
        let after = after.map(|(ordinal, id)| (ordinal, id.to_owned()));
        ids(&transcripts
            .page(Listed::Rows, "t", after.as_ref(), order, limit)
            .expect("page"))
    };
    assert_eq!(page(None, Order::Ascending, 2), ["d", "a"]);
    assert_eq!(page(Some((2, "a")), Order::Ascending, 2), ["b", "c"]);
    assert_eq!(page(None, Order::Descending, 2), ["z", "c"]);
    assert_eq!(page(Some((2, "b")), Order::Descending, 9), ["a", "d"]);

    assert_eq!(transcripts.max_ordinal("t").unwrap(), TOP);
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
    let sql = ledger();
    let add = |id: &str, body: Option<Body>, attachments: Vec<v1::Attachment>| {
        let mut item = row(id, "t", 1);
        (item.body, item.attachments) = (body, attachments);
        seed(&sql, item);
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
    seed(&sql, {
        let mut item = row("marked", "t", 2);
        item.body = marker("m-1");
        item
    });

    let transcripts = Transcripts::new(&sql);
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
        let sql = ledger();
        for (n, body) in bodies.into_iter().enumerate() {
            let mut item = row(&format!("r-{n}"), "import-i", n as u64);
            item.body = body;
            seed(&sql, item);
        }
        let scope = Transcripts::new(&sql).import_scope("import-i");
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
fn an_attempt_s_highest_row_ignores_other_attempts_and_other_suffixes() {
    let sql = ledger();
    for id in [
        "transcript-k1-1",
        "transcript-k1-2",
        "transcript-k1-10",
        "transcript-k1-extra-99",
        "transcript-k1-notnum",
        "transcript-k1-",
        "transcript-k1.70",
        "transcript-k10-80",
        "transcript-k2-50",
    ] {
        seed(&sql, row(id, "t", 1));
    }
    let highest = |key| Transcripts::new(&sql).max_persisted_row(key).expect("rows");
    assert_eq!((highest("k1"), highest("k2")), (10, 50));
    assert_eq!((highest("missing"), highest("k")), (0, 0));
}

#[test]
fn a_damaged_row_is_an_error_naming_it_never_a_skip() {
    let sql = ledger();
    let mut linking = row("linking", "t", 1);
    linking.body = text("a", Some(("artifact", "x")));
    seed(&sql, linking);
    let mut staged = row("staging", "t", 2);
    staged.body = text("a", Some((STAGED_BATCH_KIND, "b")));
    seed(&sql, staged);
    let transcripts = Transcripts::new(&sql);
    let refused = |result: Result<String, DaemonError>, id: &str| {
        let error = result.expect_err("damaged");
        assert!(matches!(error, DaemonError::Corrupt(_)), "{error:?}");
        assert!(error.to_string().contains(id), "{error}");
        assert_eq!(tonic::Status::from(error).code(), tonic::Code::Internal);
    };
    let damage = |statement: &str| assert_eq!(sql.execute(statement, []).expect("damage"), 1);

    damage("UPDATE transcript_items SET body = x'ff' WHERE id = 'linking'");
    let shown = |rows: Vec<v1::TranscriptItem>| format!("{rows:?}");
    refused(transcripts.thread_range("t", 0..=9).map(shown), "linking");
    refused(transcripts.artifact_candidates("x").map(shown), "linking");
    damage("UPDATE transcript_items SET ordinal = -1 WHERE id = 'staging'");
    let ordinals = transcripts.turn_ordinals("t", "");
    refused(ordinals.map(|found| format!("{found:?}")), "-1");

    damage("DELETE FROM transcript_items WHERE id = 'linking'");
    damage("DELETE FROM transcript_items WHERE id = 'staging'");
    refused(transcripts.artifact_candidates("x").map(shown), "linking");
    let batches = transcripts.referenced_batches(&BTreeSet::from(["b"]));
    refused(batches.map(|found| format!("{found:?}")), "staging");
}

#[test]
fn a_page_refuses_a_row_whose_body_names_another_key() {
    for (column, value) in [("ordinal", "7"), ("id", "'moved'")] {
        let sql = ledger();
        for n in 1..=3 {
            seed(&sql, row(&format!("r-{n}"), "t", n));
        }
        let moved = format!("UPDATE transcript_items SET {column} = {value} WHERE id = 'r-2'");
        assert_eq!(sql.execute(&moved, []).expect("move"), 1);
        let id = if column == "id" { "moved" } else { "r-2" };
        for order in [Order::Ascending, Order::Descending] {
            let page = Transcripts::new(&sql).page(Listed::Rows, "t", None, order, 9);
            let error = page.expect_err("moved");
            assert!(matches!(error, DaemonError::Corrupt(_)), "{error:?}");
            assert!(error.to_string().contains(id), "{error}");
        }
    }
}

#[test]
fn every_read_of_a_broken_ledger_fails() {
    let sql = broken_ledger();
    let transcripts = Transcripts::new(&sql);
    let page = |listed| transcripts.page(listed, "t", None, Order::Ascending, 1);
    for failed in [
        transcripts.get("a").is_err(),
        transcripts.contains("a").is_err(),
        transcripts.max_ordinal("t").is_err(),
        transcripts.len(Listed::Rows, "t").is_err(),
        transcripts.thread_range("t", 0..=1).is_err(),
        page(Listed::Rows).is_err(),
        page(Listed::Markers).is_err(),
        transcripts.turn_rows("t", "u").is_err(),
        transcripts.turn_ordinals("t", "u").is_err(),
        transcripts.thread_item_ids("t").is_err(),
        transcripts
            .positions("t", None, Order::Ascending, 1)
            .is_err(),
        transcripts.threads(Listed::Rows, &mut |_| true).is_err(),
        transcripts.has_marker("t", "m").is_err(),
        transcripts.max_persisted_row("k").is_err(),
        transcripts.import_scope("import-i").is_err(),
        transcripts.artifact_candidates("x").is_err(),
        transcripts
            .referenced_batches(&BTreeSet::from(["b"]))
            .is_err(),
    ] {
        assert!(failed);
    }
}
