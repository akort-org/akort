use rusqlite::Connection;

use super::{HAS_MARKER, MARKERS, POSITIONS, ROWS, STATEMENTS, Walk};
use crate::transcript::test_support::ledger;

fn plan(sql: &Connection, statement: &str) -> Vec<String> {
    let mut stmt = sql
        .prepare(&format!("EXPLAIN QUERY PLAN {statement}"))
        .expect(statement);
    let unbound = vec![rusqlite::types::Null; stmt.parameter_count()];
    stmt.query_map(rusqlite::params_from_iter(unbound), |row| row.get(3))
        .expect(statement)
        .collect::<Result<_, _>>()
        .expect(statement)
}

/// Asserts `statement` reaches every row through an index and never sorts.
pub(in crate::transcript) fn assert_seeks(sql: &Connection, name: &str, statement: &str) {
    let steps = plan(sql, statement);
    let plan = steps.join("\n");
    let scans = steps
        .iter()
        .any(|step| step.starts_with("SCAN") && step != "SCAN CONSTANT ROW");
    assert!(!scans && !plan.contains("TEMP B-TREE"), "{name}:\n{plan}");
    let inserts = statement.starts_with("INSERT");
    assert!(inserts || plan.contains("SEARCH"), "{name}:\n{plan}");
}

#[test]
fn every_statement_seeks_an_index_without_scan_or_sort() {
    let sql = ledger();
    for (name, statement) in STATEMENTS {
        assert_seeks(&sql, name, statement);
    }
    let walks: [(&str, &Walk); 3] = [
        ("rows", &ROWS),
        ("positions", &POSITIONS),
        ("markers", &MARKERS),
    ];
    for (name, walk) in walks {
        let steps = [&walk.ascending, &walk.descending];
        let statements = [walk.count, walk.first_thread, walk.next_thread]
            .into_iter()
            .chain(steps.iter().flat_map(|steps| [steps.first, steps.past]));
        for statement in statements {
            assert_seeks(&sql, name, statement);
            if name == "markers" {
                let index = plan(&sql, statement).join("\n");
                assert!(
                    index.contains("transcript_marker"),
                    "reads other rows: {index}"
                );
            }
        }
    }
}

#[test]
fn has_marker_seeks_the_marker_and_never_walks_the_threads_others() {
    let sql = ledger();
    let plan: String = sql
        .query_row(
            &format!("EXPLAIN QUERY PLAN {HAS_MARKER}"),
            ["t", "m"],
            |row| row.get(3),
        )
        .expect("plan");
    assert_eq!(
        plan,
        "SEARCH transcript_items USING COVERING INDEX transcript_marker_id (thread_id=? AND marker_id=?)"
    );
}

#[test]
fn the_plan_check_refuses_a_scan_and_a_sort() {
    let sql = ledger();
    for bad in [
        "SELECT body FROM transcript_items WHERE turn_id = ?1",
        "SELECT body FROM transcript_items WHERE thread_id = ?1 ORDER BY body",
    ] {
        let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_seeks(&sql, "bad", bad);
        }));
        assert!(refused.is_err(), "{bad}");
    }
}
