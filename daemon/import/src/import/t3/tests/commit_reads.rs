// SPDX-License-Identifier: AGPL-3.0-only
//! The statements of a whole commit read, captured while they run.

use std::collections::HashMap;

use rusqlite::Connection;
use rusqlite::limits::Limit;

use super::read_bounds::{Run, TALK, add_messages, traced};
use super::{add_sub, add_threads, lineage, umcode_db};
use crate::import::snapshots::LoadedThreadTurns;
use crate::import::t3::assemble::{Fork, Selection, Source, list_and_load};
use crate::import::t3::family::Family;
use crate::import::t3::fork_db::ForkShape;
use crate::import::t3::projects::read_projects;
use crate::import::t3::reader::Reader;
use crate::import::t3::schema::{Schema, version};
use crate::import::t3::threads::read_candidates;
use crate::import::test_support::UMCODE_FORK_SQL;

const V2: &str = "orchestration_v2_projection_messages";
const ONLY_THREAD_INDEXES: &str = "
    DROP INDEX orchestration_v2_projection_messages_thread_created_idx;
    CREATE INDEX v2_by_thread ON orchestration_v2_projection_messages(thread_id);
    DROP INDEX idx_projection_thread_messages_thread_created_id;
    CREATE INDEX v1_by_thread ON projection_thread_messages(thread_id);";

/// Every scan and sort a commit may do: part of the statement, start of the plan line, and why.
const SANCTIONED: [(&str, &str, &str); 11] = [
    ("sqlite_master", "SCAN", "the schema"),
    ("pragma_index_", "SCAN pragma_index_", "the schema"),
    (
        "FROM \"projection_projects\"",
        "SCAN projection_projects",
        "lists all projects",
    ),
    (
        "FROM \"projection_projects\"",
        "USE TEMP B-TREE FOR ORDER BY",
        "lists all projects",
    ),
    (
        "FROM \"orchestration_v2_projection_threads\"",
        "SCAN orchestration_v2_projection_threads",
        "the thread list",
    ),
    (
        "FROM \"orchestration_v2_projection_threads\"",
        "USE TEMP B-TREE FOR ORDER BY",
        "the thread list",
    ),
    (
        "FROM \"projection_threads\"",
        "SCAN projection_threads",
        "the thread list",
    ),
    (
        "FROM \"projection_threads\"",
        "USE TEMP B-TREE FOR ORDER BY",
        "the thread list",
    ),
    (
        "FROM fork_orch_todos",
        "USE TEMP B-TREE FOR LAST TERM OF ORDER BY",
        "todos with one sort key",
    ),
    (
        "FROM fork_orch_plan_decisions",
        "USE TEMP B-TREE FOR ORDER BY",
        "decisions of one plan",
    ),
    (
        "SELECT DISTINCT",
        "USE TEMP B-TREE FOR DISTINCT",
        "edges of one plan",
    ),
];

/// Runs the reads of a commit over both databases and returns the statements of each.
fn commit(
    main: &mut Connection,
    fork: &mut Connection,
    ids: &[&str],
) -> (Vec<LoadedThreadTurns>, [Vec<Run>; 2]) {
    let shape = ForkShape {
        member_links: true,
        roles: true,
        todos: true,
        plans: true,
        node_last_thread_id: true,
        node_attested_sha: true,
        node_compacted_into: true,
    };
    let ((loaded, fork_runs), main_runs) = traced(main, |main| {
        traced(fork, |fork| {
            let schema = Schema::load(main).unwrap();
            version(main, &schema).unwrap();
            read_projects(main, &schema).unwrap();
            let main = Reader::new(main);
            let fork = Reader::beside(fork, &main);
            let fork_source = Fork {
                reader: &fork,
                shape,
            };
            let cx = Source {
                family: &Family::read(&main, &schema, Some(&fork_source)),
                main: &main,
                schema: &schema,
                fork: Some(fork_source),
            };
            let candidates = read_candidates(&cx, &HashMap::new()).unwrap();
            let selection = Selection {
                ids: ids.to_vec(),
                max_messages: 40,
            };
            let (_, loaded) = list_and_load(&cx, candidates, &selection).unwrap();
            assert!(!main.failed_any() && !fork.failed_any());
            loaded
        })
    });
    (loaded, [main_runs, fork_runs])
}

fn fork_db(sql: &str) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(UMCODE_FORK_SQL).unwrap();
    conn.execute_batch(sql).unwrap();
    conn
}

/// A V2 tree with a row in every table a commit reads, and a V1 thread with a pull request.
fn full() -> [Connection; 2] {
    let links = r#","pullRequests":[{"host":"github.com","repository":"a/b","number":1,"url":"https://github.com/a/b/pull/1","source":"manual"}]"#;
    let mut root = lineage("root", None, "", "");
    root.insert_str(root.len() - 1, links);
    let main = umcode_db(&[("root", "2", &root)]);
    let child = lineage("root", Some("root"), "subagent", "");
    add_threads(&main, &[("child", "1", &child)]);
    add_sub(&main, "s", "root", Some("child"));
    add_messages(&main, "root", 200, TALK, "0");
    add_messages(&main, "child", 200, TALK, "0");
    main.execute_batch(
        "INSERT INTO projection_projects (project_id, title, workspace_root, scripts_json, created_at, updated_at)
           VALUES ('p', 'P', '/p', '[]', '1', '1');
         UPDATE orchestration_v2_projection_threads SET active_provider_thread_id = 'pt-' || thread_id;
         INSERT INTO orchestration_v2_projection_provider_threads
           (provider_thread_id, thread_id, provider, status, updated_at, payload_json)
           VALUES ('pt-root', 'root', 'claude', 'idle', '1', '{}');
         INSERT INTO orchestration_v2_projection_provider_sessions
           (provider_session_id, thread_id, provider, status, model, updated_at, payload_json)
           VALUES ('a', 'root', 'claude', 'idle', 'old', '1', '{}'),
             ('b', 'root', 'claude', 'idle', 'new', '3', '{}'),
             ('c', 'root', 'claude', 'idle', 'older', '2', '{}');
         INSERT INTO orchestration_v2_projection_runs
           (run_id, thread_id, ordinal, provider, status, requested_at, payload_json)
           VALUES ('r1', 'root', 1, 'claude', 'completed', '1', '{}'),
             ('r2', 'root', 2, 'claude', 'completed', '1', '{}');
         INSERT INTO orchestration_v2_projection_plans
           (plan_id, thread_id, run_id, node_id, kind, status, payload_json)
           VALUES ('a', 'root', 'r1', 'n', 'proposed_plan', 'active', '{\"markdown\":\"first\"}'),
             ('b', 'root', 'r2', 'n', 'proposed_plan', 'active', '{\"markdown\":\"lower id\"}'),
             ('c', 'root', 'r2', 'n', 'proposed_plan', 'active', '{\"markdown\":\"chosen\"}'),
             ('d', 'child', NULL, 'n', 'todo_list', 'active', '{\"steps\":[]}'),
             ('e', 'child', NULL, 'n', 'todo_list', 'active', '{\"steps\":[{\"text\":\"step\",\"status\":\"pending\"}]}');
         INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at)
           VALUES ('old', 'p', 'Old', '1', '1');
         INSERT INTO projection_thread_messages
           (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
           VALUES ('o', 'old', 'user', 'from v1', 0, '1', '1');
         INSERT INTO projection_thread_pull_requests (thread_id, host, repository, number, url, source, linked_at)
           VALUES ('old', 'github.com', 'a/b', 2, 'https://github.com/a/b/pull/2', 'manual', '1');",
    )
    .unwrap();
    let fork = fork_db(
        "INSERT INTO fork_orch_plans (plan_id, root_thread_id, title, state, revision, created_by, created_at, updated_at)
           VALUES ('plan_1', 'root', 'Ship', 'active', 1, 'a', '1', '1');
         INSERT INTO fork_orch_plan_nodes
           (plan_id, node_id, title, kind, status, sort_key, revision, created_at, updated_at)
           VALUES ('plan_1', 'a', 'A', 'lane', 'pending', 1, 1, '1', '1'),
             ('plan_1', 'b', 'B', 'lane', 'pending', 2, 1, '1', '1');
         INSERT INTO fork_orch_plan_edges VALUES ('plan_1', 'b', 'a');
         INSERT INTO fork_orch_todos (thread_id, id, title, status, origin_thread_id, sort_key, revision, created_at, updated_at)
           VALUES ('root', 'x', 'Todo', 'pending', 'root', 1, 1, '1', '1');",
    );
    [main, fork]
}

/// The plan lines of a statement that scan a table or sort rows.
fn costly(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let mut rows = stmt.raw_query();
    let mut found = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        let line: String = row.get("detail").unwrap();
        let scans = line.starts_with("SCAN") && line != "SCAN CONSTANT ROW";
        if scans || line.contains("TEMP B-TREE") || line.contains("AUTOMATIC") {
            found.push(line);
        }
    }
    found
}

#[test]
fn commit_reads_neither_scan_nor_sort_beyond_the_named_statements() {
    for (indexes, order) in [
        ("", "ORDER BY created_at DESC, message_id DESC LIMIT ?2"),
        (ONLY_THREAD_INDEXES, "ORDER BY rowid DESC LIMIT ?2"),
    ] {
        let [mut main, mut fork] = full();
        main.execute_batch(indexes).unwrap();
        let (loaded, [main_runs, fork_runs]) = commit(&mut main, &mut fork, &["root", "old"]);
        let tree = loaded[0].tree.as_ref().expect("root has a tree");
        assert_eq!((tree.agents.len(), tree.plan_nodes.len()), (1, 2));
        assert_eq!((tree.todos.len(), tree.prs.len()), (2, 1));
        assert_eq!(tree.root_system[0].text, "chosen");
        assert_eq!(loaded[0].turns.last().unwrap().text, "message 200");
        assert_eq!(loaded[1].turns[0].text, "from v1");

        for part in [
            order,
            "octet_length(payload_json)",
            "max(+plan.plan_id)",
            "+plan.run_id IS NULL",
            "max(ifnull(updated_at",
            "WHERE subagent_id = ?1",
            "WHERE provider_thread_id = ?1",
            "WHERE subagent_id > ?1",
            "FROM projection_thread_pull_requests",
            "FROM \"projection_projects\"",
        ] {
            let ran = main_runs.iter().any(|run| run.sql.contains(part));
            assert!(ran, "{part} did not run");
        }
        for part in [
            "fork_orch_plan_findings",
            "FROM fork_orch_members WHERE thread_id > ?1",
            "SELECT DISTINCT",
        ] {
            let ran = fork_runs.iter().any(|run| run.sql.contains(part));
            assert!(ran, "{part} did not run");
        }

        let mut offenders = Vec::new();
        for (conn, runs) in [(&main, &main_runs), (&fork, &fork_runs)] {
            // The reader explains each statement before it runs it.
            let ran = runs.iter().filter(|run| !run.sql.starts_with("EXPLAIN"));
            for run in ran {
                for line in costly(conn, &run.sql) {
                    let sanctioned = SANCTIONED
                        .iter()
                        .any(|(part, start, _)| run.sql.contains(part) && line.starts_with(start));
                    if !sanctioned {
                        offenders.push(format!("{line}: {}", run.sql));
                    }
                }
            }
        }
        assert!(offenders.is_empty(), "{offenders:#?}");
    }
}

/// A selected thread of `selected` messages among `others` threads that hold 1 MB payloads.
fn many(selected: usize, others: usize, indexes: &str) -> Connection {
    let conn = umcode_db(&[("t", "9", &lineage("t", None, "", ""))]);
    conn.execute_batch(indexes).unwrap();
    add_messages(&conn, "t", selected, TALK, "0");
    for other in 0..others {
        let (id, child) = (format!("o{other}"), format!("c{other}"));
        add_threads(&conn, &[(&id, "1", &lineage(&id, None, "", ""))]);
        let payload = lineage(&id, Some(&id), "subagent", "");
        add_threads(&conn, &[(&child, "1", &payload)]);
        add_sub(&conn, &format!("s{other}"), &id, Some(&child));
        for thread in [&id, &child] {
            add_messages(&conn, thread, 3, TALK, "0");
        }
    }
    conn.execute_batch(&format!(
        "UPDATE {V2} SET payload_json = json_object('text', printf('%.*c', 1000000, 'x')) WHERE thread_id <> 't';
         UPDATE orchestration_v2_projection_subagents
           SET payload_json = json_object('prompt', printf('%.*c', 1000000, 'x'));"
    ))
    .unwrap();
    conn
}

#[test]
fn commit_reads_of_a_selected_thread_do_not_grow_with_it_or_with_other_threads() {
    for indexes in ["", ONLY_THREAD_INDEXES] {
        let reads = [(500, 2), (5_000, 2), (500, 20)].map(|(selected, others)| {
            let mut main = many(selected, others, indexes);
            // Loading a longer value than this fails the statement, so no other payload is read.
            main.set_limit(Limit::SQLITE_LIMIT_LENGTH, 100_000).unwrap();
            let (loaded, [runs, _]) = commit(&mut main, &mut fork_db(""), &["t"]);
            assert_eq!(loaded[0].truncated_earlier, selected - 40);
            // The list looks at one row of each thread; the loader names its order or its row.
            let loads = runs.iter().filter(|run| {
                run.reads_messages()
                    && !run.sql.starts_with("EXPLAIN")
                    && (run.sql.contains("ORDER BY") || run.sql.contains("WHERE rowid = ?1"))
            });
            let steps: Vec<i32> = loads.map(|run| run.steps).collect();
            assert_eq!(steps.len(), 41, "one walk and the text of 40 messages");
            steps.iter().sum::<i32>()
        });
        assert_eq!(reads[0], reads[1], "a longer thread");
        assert_eq!(reads[0], reads[2], "more threads that are not selected");
    }
}

#[test]
fn an_oversized_payload_is_loaded_only_for_a_selected_thread() {
    let mut main = many(5, 2, "");
    main.set_limit(Limit::SQLITE_LIMIT_LENGTH, 100_000).unwrap();
    let schema = Schema::load(&main).unwrap();
    let load = |id: &str| {
        let reader = Reader::new(&main);
        let share = crate::import::t3::raw::TurnShare {
            turns: 40,
            bytes: 1 << 20,
        };
        crate::import::t3::turns::load_one_thread(&reader, &schema, id, &share)
    };
    assert!(load("o0").is_err(), "the limit stops a load of the payload");
    assert!(load("t").is_ok());
    let (loaded, _) = commit(&mut main, &mut fork_db(""), &["t"]);
    assert_eq!(loaded[0].turns.len(), 5);
}
