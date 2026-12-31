//! T58: both caps hold after every write, what they remove, and what a removed call still answers.

use super::call_tests::{THREAD, attempt, finish, in_tx, item, key, open};
use super::limits::{DROP_OLDEST_ROWS, OLDEST_BODIES};
use super::*;
use crate::transcript::test_support::ledger;

/// `(row_count, body_bytes)` as stored, asserting that they equal a recount and stay within `caps`.
fn checked_totals(tx: &Tx, caps: &Caps) -> (i64, i64) {
    let read = |sql: &str| -> (i64, i64) {
        tx.sql
            .query_row(sql, [], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect(sql)
    };
    let stored = read("SELECT row_count, body_bytes FROM tool_output_totals");
    let counted = read("SELECT COUNT(*), COALESCE(SUM(LENGTH(body)), 0) FROM tool_outputs");
    assert_eq!(stored, counted);
    assert!(
        stored.0 <= caps.rows && stored.1 <= caps.body_bytes,
        "{stored:?}"
    );
    stored
}

fn ids(tx: &Tx, filter: &str) -> Vec<(String, String)> {
    let sql = format!("SELECT intent_key, call_id FROM tool_outputs WHERE {filter} ORDER BY rowid");
    let mut stmt = tx.sql.prepare(&sql).expect("prepare");
    let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
    rows.expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

fn output(tx: &Tx, key: CallKey<'_>) -> OutputBody {
    let found = find_output(tx.sql, &key.identity()).expect("readable");
    let found = found.expect("a known call");
    assert_eq!(found.thread_id, THREAD);
    found.body
}

/// Every transcript row and every tracked call.
fn seen(tx: &Tx) -> (Vec<v1::TranscriptItem>, Vec<(String, String)>) {
    let items = tx.transcripts().thread_range(THREAD, 0..=u64::MAX);
    (items.expect("items"), ids(tx, "TRUE"))
}

/// 4,000 bytes that differ per call.
fn body(call: usize) -> String {
    format!("{call:04}").repeat(1_000)
}

const SMALL_BODIES: Caps = Caps {
    body_bytes: 64 * 1024,
    body_room: 16 * 1024,
    rows: 1_000,
};

const FEW_ROWS: Caps = Caps {
    body_bytes: 64 * 1024,
    body_room: 16 * 1024,
    rows: 100,
};

#[test]
fn a_thousand_outputs_add_no_entity_row() {
    in_tx(|tx| {
        let written = tx.savepoint(|tx| {
            for call in 0..1_000 {
                let id = call.to_string();
                open(tx, &CAPS, key("intent", 1, &id));
                finish(tx, &CAPS, key("intent", 1, &id), &body(call));
            }
            Ok::<_, DaemonError>(())
        });
        written.expect("usable").expect("written");
        let entities: i64 = tx
            .sql
            .query_row("SELECT COUNT(*) FROM entities", [], |row| row.get(0))
            .expect("entities");
        assert_eq!(entities, 0);
        assert!(tx.rows::<v1::Artifact>().is_empty() && tx.rows::<v1::Chunk>().is_empty());
        assert_eq!(checked_totals(tx, &CAPS), (1_000, 4_000_000));
    });
}

#[test]
fn an_open_attempt_never_stores_more_than_the_cap_and_keeps_its_newest_outputs() {
    const CALLS: usize = 48;
    in_tx(|tx| {
        for call in 0..CALLS {
            let id = call.to_string();
            open(tx, &SMALL_BODIES, key("intent", 1, &id));
            let finished = finish(tx, &SMALL_BODIES, key("intent", 1, &id), &body(call));
            assert_eq!(finished, CallFinished::Finished);
            let (rows, _) = checked_totals(tx, &SMALL_BODIES);
            assert_eq!(rows, call as i64 + 1, "a running attempt keeps its rows");
        }
        let kept: Vec<String> = ids(tx, "body IS NOT NULL")
            .into_iter()
            .map(|(_, call)| call)
            .collect();
        assert!(kept.len() >= 12, "{kept:?}");
        let newest: Vec<String> = (CALLS - kept.len()..CALLS).map(|n| n.to_string()).collect();
        assert_eq!(kept, newest);

        let first = key("intent", 1, "0");
        assert_eq!(output(tx, first), OutputBody::Removed);
        let before = seen(tx);
        assert_eq!(
            finish(tx, &SMALL_BODIES, first, "late"),
            CallFinished::Repeated
        );
        assert_eq!(open(tx, &SMALL_BODIES, first), CallOpened::Replay);
        assert_eq!(seen(tx), before);
    });
}

#[test]
fn bodies_of_ended_attempts_go_first_and_take_their_rows_along() {
    in_tx(|tx| {
        for intent in ["running", "ended"] {
            for call in 0..8 {
                let id = call.to_string();
                open(tx, &SMALL_BODIES, key(intent, 1, &id));
                finish(tx, &SMALL_BODIES, key(intent, 1, &id), &body(call));
            }
        }
        finalize_attempt(tx, &attempt("ended", 1));
        assert_eq!(checked_totals(tx, &SMALL_BODIES), (16, 64_000));

        open(tx, &SMALL_BODIES, key("running", 1, "8"));
        finish(tx, &SMALL_BODIES, key("running", 1, "8"), &body(8));
        // 64,000 bytes shrink to 48,000, the first step that leaves 16 KiB free.
        assert_eq!(checked_totals(tx, &SMALL_BODIES), (13, 52_000));
        assert_eq!(
            ids(tx, "intent_key = 'running' AND body IS NOT NULL").len(),
            9
        );
        let left: Vec<String> = ids(tx, "intent_key = 'ended'")
            .into_iter()
            .map(|(_, call)| call)
            .collect();
        assert_eq!(left, ["4", "5", "6", "7"]);
        assert_eq!(output(tx, key("ended", 1, "0")), OutputBody::Removed);
    });
}

#[test]
fn an_output_that_does_not_fit_after_256_removals_is_not_stored() {
    let caps = Caps {
        body_bytes: 300,
        body_room: 1,
        rows: 1_000,
    };
    in_tx(|tx| {
        for call in 0..300 {
            let id = call.to_string();
            open(tx, &caps, key("intent", 1, &id));
            finish(tx, &caps, key("intent", 1, &id), "x");
        }
        assert_eq!(checked_totals(tx, &caps), (300, 300));
        let big = key("intent", 1, "big");
        open(tx, &caps, big);
        assert_eq!(
            finish(tx, &caps, big, &"y".repeat(290)),
            CallFinished::Finished
        );
        assert_eq!(checked_totals(tx, &caps), (301, 44));
        let item = item(tx, big);
        assert!(item.attachments.is_empty());
        assert!(matches!(
            &item.body,
            Some(Body::Tool(tool)) if tool.outcome == Some(v1::ToolOutcome::Succeeded as i32)
        ));
        assert_eq!(output(tx, big), OutputBody::Absent);
    });
}

#[test]
fn the_row_count_never_exceeds_its_cap_and_open_rows_survive() {
    in_tx(|tx| {
        for id in ["open-1", "open-2", "open-3"] {
            open(tx, &FEW_ROWS, key("running", 1, id));
        }
        // All in one instant, so no cleanup by age could keep up.
        for call in 0..1_200 {
            let id = call.to_string();
            let call = key("running", 1, &id);
            assert!(matches!(open(tx, &FEW_ROWS, call), CallOpened::New { .. }));
            checked_totals(tx, &FEW_ROWS);
            assert_eq!(finish(tx, &FEW_ROWS, call, ""), CallFinished::Finished);
            checked_totals(tx, &FEW_ROWS);
        }
        for turn in 0..1_200 {
            let intent = format!("ended-{turn}");
            let call = key(&intent, 1, "call");
            assert!(matches!(open(tx, &FEW_ROWS, call), CallOpened::New { .. }));
            finish(tx, &FEW_ROWS, call, "");
            finalize_attempt(tx, &attempt(&intent, 1));
            checked_totals(tx, &FEW_ROWS);
        }
        let open_rows = ids(tx, "state = 'open'");
        let open_rows: Vec<&str> = open_rows.iter().map(|(_, call)| call.as_str()).collect();
        assert_eq!(open_rows, ["open-1", "open-2", "open-3"]);
    });
}

#[test]
fn with_only_open_rows_a_new_call_is_ambiguous_at_once() {
    let caps = Caps {
        rows: 5,
        ..FEW_ROWS
    };
    in_tx(|tx| {
        for call in 0..5 {
            open(tx, &caps, key("intent", 1, &call.to_string()));
        }
        let sixth = key("intent", 1, "sixth");
        assert_eq!(
            open(tx, &caps, sixth),
            CallOpened::Untracked {
                identity: sixth.identity()
            }
        );
        assert_eq!(checked_totals(tx, &caps), (5, 0));
        let before = seen(tx);
        assert_eq!(finish(tx, &caps, sixth, "out"), CallFinished::Repeated);
        assert_eq!(open(tx, &caps, sixth), CallOpened::Replay);
        assert_eq!(seen(tx), before);
        assert_eq!(output(tx, sixth), OutputBody::Absent);
    });
}

#[test]
fn a_replay_after_eviction_writes_nothing_and_another_generation_is_a_new_call() {
    in_tx(|tx| {
        let evicted = [key("running", 1, "a"), key("ended", 1, "a")];
        for call in evicted {
            open(tx, &FEW_ROWS, call);
            finish(tx, &FEW_ROWS, call, "output");
        }
        finalize_attempt(tx, &attempt("ended", 1));
        for call in 0..200 {
            let id = format!("filler-{call}");
            open(tx, &FEW_ROWS, key("running", 1, &id));
            finish(tx, &FEW_ROWS, key("running", 1, &id), "");
            checked_totals(tx, &FEW_ROWS);
        }
        assert!(ids(tx, "call_id = 'a'").is_empty(), "both rows are gone");

        let before = seen(tx);
        for call in evicted {
            assert_eq!(open(tx, &FEW_ROWS, call), CallOpened::Replay);
            assert_eq!(
                finish(tx, &FEW_ROWS, call, "output"),
                CallFinished::Repeated
            );
            assert_eq!(output(tx, call), OutputBody::Removed);
        }
        assert_eq!(seen(tx), before);

        let next = key("running", 2, "a");
        assert_eq!(
            open(tx, &FEW_ROWS, next),
            CallOpened::New {
                identity: next.identity()
            }
        );
        checked_totals(tx, &FEW_ROWS);
    });
}

#[test]
fn the_first_write_of_a_connection_recounts_the_totals_also_after_a_rollback() {
    const WRONG: &str = "UPDATE tool_output_totals SET body_bytes = 9, row_count = 9";
    in_tx(|tx| {
        tx.sql.execute(WRONG, []).expect("wrong totals");
        let undone = tx.savepoint(|tx| {
            open(tx, &CAPS, key("intent", 1, "undone"));
            checked_totals(tx, &CAPS);
            Err::<(), _>(DaemonError::Invalid("undo".into()))
        });
        assert!(undone.expect("usable").is_err());
        open(tx, &CAPS, key("intent", 1, "a"));
        finish(tx, &CAPS, key("intent", 1, "a"), "abc");
        assert_eq!(checked_totals(tx, &CAPS), (1, 3));

        // What a new connection finds: the marker is gone, the stored totals are not.
        tx.sql
            .execute_batch(&format!("DROP TABLE temp.tool_outputs_counted; {WRONG}"))
            .expect("restart");
        finish(tx, &CAPS, key("intent", 1, "a"), "abc");
        open(tx, &CAPS, key("intent", 1, "b"));
        assert_eq!(checked_totals(tx, &CAPS), (2, 3));
    });
}

#[test]
fn the_schema_file_stays_below_its_line_cap_and_loads() {
    let lines = include_str!("../../migrations/0001_init.sql")
        .lines()
        .count();
    assert!(lines < 1_000, "{lines}");
    let sql = ledger();
    let totals: (i64, i64) = sql
        .query_row(
            "SELECT row_count, body_bytes FROM tool_output_totals",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the totals row");
    assert_eq!(totals, (0, 0));
}

#[test]
fn the_oldest_rows_are_found_through_an_index_without_a_sort() {
    let sql = ledger();
    for (statement, index) in [
        (OLDEST_BODIES, "tool_outputs_body_idx"),
        (DROP_OLDEST_ROWS, "tool_outputs_row_idx"),
    ] {
        let mut stmt = sql
            .prepare(&format!("EXPLAIN QUERY PLAN {statement}"))
            .expect(statement);
        let steps: Vec<String> = stmt
            .query_map([1], |row| row.get(3))
            .expect(statement)
            .collect::<Result<_, _>>()
            .expect(statement);
        let plan = steps.join("\n");
        assert!(plan.contains(index) && !plan.contains("B-TREE"), "{plan}");
    }
}
