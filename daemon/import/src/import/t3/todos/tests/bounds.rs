// SPDX-License-Identifier: AGPL-3.0-only

use super::*;
use crate::import::t3::reader::MAX_ID_BYTES;

#[test]
fn a_note_cut_inside_a_word_is_redacted_and_an_over_long_id_skips_its_row() {
    let (fork, main) = (db(UMCODE_FORK_SQL), db(UMCODE_MAIN_SQL));
    let jwt = format!("eyJhbGciOiJIUzI1NiJ9.{}", "eyJzdWIi".repeat(700));
    let long = "a".repeat(MAX_ID_BYTES + 1);
    let parked = Row {
        front: Some("parked"),
        why: Some(&jwt),
        unpark: Some("ok"),
        ..PLAIN
    };
    add(&fork, 1, &parked);
    add(&fork, 2, &Row { id: &long, ..PLAIN });
    let (todos, log) = read(Some(&fork), &main);
    assert_eq!(todos.len(), 1);
    assert_eq!(todos[0].reason.as_deref(), Some("[redacted]"));
    for warned in [
        "\"umcode_id_too_long\" query=\"umcode_todos\" count=1",
        "\"umcode_text_redacted\" query=\"umcode_todos\" count=1",
    ] {
        assert!(log.contains(warned), "{warned}: {log}");
    }

    let only = db(UMCODE_FORK_SQL);
    add(&only, 1, &Row { id: &long, ..PLAIN });
    add_plan(
        &main,
        "p",
        None,
        "todo_list",
        "active",
        &steps(&[("native", "pending")]),
    );
    let (todos, _) = read(Some(&only), &main);
    assert!(
        todos.is_empty(),
        "a skipped live row still outranks the native list"
    );
}

#[test]
fn the_todo_and_plan_reads_sort_no_more_than_one_group_of_equal_keys() {
    let (fork, main) = (db(UMCODE_FORK_SQL), db(UMCODE_MAIN_SQL));
    for (filter, order) in FORK_TODO_READS {
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT title {FORK_TODOS_FILTER} AND {filter} ORDER BY {order} LIMIT 9"
        );
        let mut plan = fork.prepare(&sql).unwrap();
        let steps: Vec<String> = plan
            .query_map(["t"], |row| row.get("detail"))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            !steps.iter().any(|s| s == "USE TEMP B-TREE FOR ORDER BY"),
            "{steps:?}"
        );
    }
    add_run(&main, "r", 1);
    add_plan(
        &main,
        "p",
        Some("r"),
        "todo_list",
        "active",
        &steps(&[("one", "pending")]),
    );
    let (todos, log) = read(None, &main);
    assert_eq!((titles(&todos), log.as_str()), (vec!["one"], ""));
}

#[test]
fn a_plan_of_a_run_is_found_without_the_thread_index() {
    let main = db(UMCODE_MAIN_SQL);
    main.execute_batch("DROP INDEX orchestration_v2_projection_plans_thread_idx;")
        .unwrap();
    add_run(&main, "r", 1);
    add_plan(
        &main,
        "p",
        Some("r"),
        "todo_list",
        "active",
        &steps(&[("one", "pending")]),
    );
    let (todos, log) = read(None, &main);
    assert_eq!(titles(&todos), ["one"]);
    assert!(log.contains("umcode_query_refused"), "{log}");
}

#[test]
fn runs_with_equal_or_missing_ordinals_still_choose_the_greatest_plan_id() {
    const SORTED: &str = "SELECT plan.plan_id FROM orchestration_v2_projection_runs AS owner
        CROSS JOIN orchestration_v2_projection_plans AS plan
        ON plan.run_id = owner.run_id AND plan.thread_id = owner.thread_id
        WHERE owner.thread_id = 't' ORDER BY owner.ordinal DESC, plan.plan_id DESC LIMIT 1";
    // Either end of the insertion order would be right by chance in one of the two.
    let indexes = ["thread_id, ordinal", "thread_id, ordinal DESC", "thread_id"];
    for (index, descending) in indexes
        .into_iter()
        .flat_map(|index| [(index, false), (index, true)])
    {
        for (ordinals, expected) in [
            (["2", "2", "1"], "b"),
            (["1", "2", "2"], "c"),
            (["NULL", "NULL", "NULL"], "c"),
            (["1", "NULL", "NULL"], "a"),
        ] {
            let main = db(UMCODE_MAIN_SQL);
            main.execute_batch(&format!(
                "DROP TABLE orchestration_v2_projection_runs;
                 CREATE TABLE orchestration_v2_projection_runs (run_id TEXT PRIMARY KEY, thread_id TEXT, ordinal);
                 CREATE INDEX by_thread ON orchestration_v2_projection_runs({index});"
            ))
            .unwrap();
            let mut rows: Vec<_> = ["a", "b", "c"].into_iter().zip(ordinals).collect();
            if descending {
                rows.reverse();
            }
            for (id, ordinal) in rows {
                main.execute_batch(&format!(
                    "INSERT INTO orchestration_v2_projection_runs VALUES ('r{id}', 't', {ordinal});"
                ))
                .unwrap();
                let run = format!("r{id}");
                let text = steps(&[(id, "pending")]);
                add_plan(&main, id, Some(&run), "todo_list", "active", &text);
            }
            let sorted: String = main.query_row(SORTED, [], |row| row.get(0)).unwrap();
            assert_eq!(sorted, expected);
            let (todos, log) = read(None, &main);
            assert_eq!(titles(&todos), [expected], "{index}: {ordinals:?}");
            assert_eq!(log, "");
        }
    }
}
