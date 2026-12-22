use rusqlite::Connection;

use super::{MARKERS, POSITIONS, ROWS, STATEMENTS, Walk};
use crate::transcript::test_support::ledger;

/// Asserts `statement` reaches every row through an index and never sorts.
pub(in crate::transcript) fn assert_seeks(sql: &Connection, name: &str, statement: &str) {
    let mut stmt = sql
        .prepare(&format!("EXPLAIN QUERY PLAN {statement}"))
        .expect(name);
    let unbound = vec![rusqlite::types::Null; stmt.parameter_count()];
    let steps: Vec<String> = stmt
        .query_map(rusqlite::params_from_iter(unbound), |row| row.get(3))
        .expect(name)
        .collect::<Result<_, _>>()
        .expect(name);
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
        for steps in [&walk.ascending, &walk.descending] {
            for statement in [
                steps.first,
                steps.past,
                steps.first_thread,
                steps.next_thread,
            ] {
                assert_seeks(&sql, name, statement);
            }
        }
    }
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
