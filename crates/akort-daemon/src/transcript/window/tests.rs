use std::ops::ControlFlow;

use akort_proto::v1;
use prost::Message;

use super::{BODIES_AFTER, BODIES_BEFORE, PAST_ORDINAL, WALK_CHUNK};
use crate::state::ref_id;
use crate::transcript::sql::tests::assert_seeks;
use crate::transcript::test_support::{ledger, row, seed};
use crate::transcript::{Order, Transcripts};
use crate::transcript_work;

#[test]
fn every_window_statement_seeks_an_index_without_scan_or_sort() {
    let sql = ledger();
    for (name, statement) in [
        ("past ordinal", PAST_ORDINAL),
        ("bodies after", BODIES_AFTER),
        ("bodies before", BODIES_BEFORE),
    ] {
        assert_seeks(&sql, name, statement);
    }
}

#[test]
fn a_walk_crosses_chunks_in_order_and_reads_no_row_past_its_break() {
    let sql = ledger();
    let rows = 3 * WALK_CHUNK as u64;
    // Four rows share each ordinal, so chunk edges fall between equal ordinals too.
    let id = |n: u64| format!("i-{n:04}");
    (0..rows).for_each(|n| seed(&sql, row(&id(n), "thread", n / 4)));
    seed(&sql, row("other", "thread-2", 0));
    let transcripts = Transcripts::new(&sql);
    let start = rows / 2;
    let forward: Vec<String> = (start + 1..rows).map(id).collect();
    let backward: Vec<String> = (0..start).rev().map(id).collect();
    for (order, expected) in [(Order::Ascending, forward), (Order::Descending, backward)] {
        for stop in [1, WALK_CHUNK - 1, WALK_CHUNK, WALK_CHUNK + 1, usize::MAX] {
            let mut seen = Vec::new();
            transcript_work::reset();
            transcripts
                .walk_bodies("thread", (start / 4, id(start)), order, &mut |body| {
                    seen.push(ref_id(&v1::TranscriptItem::decode(body)?.r#ref));
                    Ok(if seen.len() == stop {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    })
                })
                .expect("walk");
            let expected = &expected[..stop.min(expected.len())];
            assert_eq!(seen, expected, "{order:?} {stop}");
            assert_eq!(transcript_work::take().rows_visited, seen.len() as u64);
        }
    }
}

#[test]
fn rows_past_an_ordinal_start_at_the_next_one() {
    let sql = ledger();
    const TOP: u64 = i64::MAX as u64;
    for (id, ordinal) in [("c", 1), ("b", 2), ("a", 2), ("d", TOP)] {
        seed(&sql, row(id, "thread", ordinal));
    }
    let transcripts = Transcripts::new(&sql);
    let ids = |after, limit| -> Vec<String> {
        let rows = transcripts.past_ordinal("thread", after, limit);
        rows.expect("rows")
            .iter()
            .map(|row| ref_id(&row.r#ref))
            .collect()
    };
    assert_eq!(ids(0, 9), ["c", "a", "b", "d"]);
    assert_eq!(ids(1, 2), ["a", "b"]);
    assert_eq!(ids(2, 9), ["d"]);
    assert!(ids(TOP, 9).is_empty() && ids(u64::MAX, 9).is_empty());
    assert_eq!(
        transcripts.newest_ordinal("thread").expect("newest"),
        Some(TOP)
    );
    assert_eq!(transcripts.newest_ordinal("missing").expect("newest"), None);
}
