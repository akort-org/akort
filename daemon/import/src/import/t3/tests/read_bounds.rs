// SPDX-License-Identifier: AGPL-3.0-only
//! The work of each read stays bounded however long a thread is.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::{Connection, StatementStatus};

use super::{add_sub, add_threads, lineage, listing, umcode_db};
use crate::import::t3::assemble::{Selection, Source, list_and_load};
use crate::import::t3::family::Family;
use crate::import::t3::raw::TurnShare;
use crate::import::t3::reader::Reader;
use crate::import::t3::schema::Schema;
use crate::import::t3::threads::read_candidates;
use crate::import::t3::todos::{read_proposed_plan, read_todos};
use crate::import::t3::turns::load_one_thread;
use crate::import::umcode::AgentSlot;

/// A statement over this many steps must be answered by an index alone.
const CHEAP_STEPS: i32 = 5_000;
const V2: &str = "orchestration_v2_projection_messages";

pub(in crate::import::t3) struct Run {
    pub sql: String,
    pub steps: i32,
}

impl Run {
    /// Looks at the role of messages, so it cannot be answered by an index alone.
    pub fn reads_messages(&self) -> bool {
        self.sql.contains("projection_") && self.sql.contains("lower(role)")
    }
}

pub(in crate::import::t3) fn traced<T>(
    conn: &mut Connection,
    run: impl FnOnce(&Connection) -> T,
) -> (T, Vec<Run>) {
    let runs = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&runs);
    let watch = move |event: TraceEvent<'_>| {
        if let TraceEvent::Profile(stmt, _) = event {
            sink.lock().unwrap().push(Run {
                sql: stmt.sql().into_owned(),
                steps: stmt.get_status(StatementStatus::VmStep),
            });
        }
    };
    conn.trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(watch))
        .unwrap();
    let out = run(conn);
    conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
        .unwrap();
    let runs = std::mem::take(&mut *runs.lock().unwrap());
    (out, runs)
}

/// `count` rows of one thread; `role` and `streaming` are SQL over the row number `i`.
pub(super) fn add_messages(
    conn: &Connection,
    thread: &str,
    count: usize,
    role: &str,
    streaming: &str,
) {
    conn.execute_batch(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})
         INSERT INTO {V2} (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
         SELECT '{thread}-' || printf('%06d', i), '{thread}', {role}, {streaming},
           printf('%06d', i), '1', json_object('text', 'message ' || i) FROM n;"
    ))
    .unwrap();
}

pub(super) const TALK: &str = "CASE i % 2 WHEN 0 THEN 'assistant' ELSE 'user' END";

fn one_thread(count: usize, role: &str, streaming: &str) -> Connection {
    let conn = umcode_db(&[("t", "1", &lineage("t", None, "", ""))]);
    add_messages(&conn, "t", count, role, streaming);
    conn
}

fn share(turns: usize) -> TurnShare {
    TurnShare {
        turns,
        bytes: 1 << 20,
    }
}

#[test]
fn read_bounds_of_message_text_do_not_grow_with_the_thread() {
    for limit in [3, 40] {
        let steps = [2_000, 9_000].map(|count| {
            let mut conn = one_thread(count, TALK, "0");
            let schema = Schema::load(&conn).unwrap();
            let (loaded, runs) = traced(&mut conn, |conn| {
                load_one_thread(&Reader::new(conn), &schema, "t", &share(limit)).unwrap()
            });
            assert_eq!(loaded.truncated_earlier, count - limit);
            let reads: Vec<i32> = runs
                .iter()
                .filter(|run| run.reads_messages())
                .map(|run| run.steps)
                .collect();
            assert!(!reads.is_empty());
            reads.iter().sum::<i32>()
        });
        assert_eq!(steps[0], steps[1], "limit {limit}");
        let bound = 100 * (limit as i32 + 1) + 100;
        assert!(steps[1] <= bound, "limit {limit}: {steps:?} over {bound}");
    }
}

/// The plan lines that read a table, each as SQLite words it.
fn table_reads(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let mut rows = stmt.raw_query();
    let mut found = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        let detail: String = row.get("detail").unwrap();
        if detail.starts_with("SCAN") || detail.starts_with("SEARCH") {
            found.push(detail);
        }
    }
    found
}

fn lists_threads(read: &str) -> bool {
    let table = read.split(' ').nth(1).unwrap_or_default();
    read.starts_with("SCAN")
        && ["orchestration_v2_projection_threads", "projection_threads"].contains(&table)
}

#[test]
fn read_bounds_of_listing_and_loading_leave_long_reads_to_an_index() {
    let mut conn = umcode_db(&[("root", "2", &lineage("root", None, "", ""))]);
    add_threads(
        &conn,
        &[("child", "1", &lineage("root", Some("root"), "subagent", ""))],
    );
    add_sub(&conn, "s", "root", Some("child"));
    add_messages(&conn, "root", 9_000, TALK, "0");
    add_messages(&conn, "child", 9_000, TALK, "0");
    conn.execute_batch(
        "INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at)
           VALUES ('old', 'p', 'Old', '1', '1');
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 9000)
         INSERT INTO projection_thread_messages
           (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
         SELECT 'o' || i, 'old', 'user', 'q', 0, printf('%06d', i), '1' FROM n;",
    )
    .unwrap();

    let ((listed, loaded), runs) = traced(&mut conn, |conn| {
        let listed = listing(conn);
        let schema = Schema::load(conn).unwrap();
        let main = Reader::new(conn);
        let cx = Source {
            main: &main,
            schema: &schema,
            fork: None,
            family: &Family::read(&main, &schema, None),
        };
        let candidates = read_candidates(&cx, &HashMap::new()).unwrap();
        let selection = Selection {
            ids: vec!["root", "old"],
            max_messages: 40,
        };
        let (_, loaded) = list_and_load(&cx, candidates, &selection).unwrap();
        (listed, loaded)
    });
    assert_eq!(listed.threads.len(), 2);
    let tree = loaded[0].tree.as_ref().expect("root has a tree");
    assert_eq!(tree.agents.len(), 1);
    assert!(tree.agents[0].turns.len() > 1, "the child was loaded");
    assert!(loaded[1].truncated_earlier > 0, "the V1 thread was loaded");

    let long: Vec<&Run> = runs.iter().filter(|run| run.steps > CHEAP_STEPS).collect();
    assert!(!long.is_empty(), "the counts of 9,000 rows are long reads");
    let offenders: Vec<String> = long
        .iter()
        .filter(|run| {
            let reads = table_reads(&conn, &run.sql);
            !reads
                .iter()
                .all(|read| read.contains("COVERING INDEX") || lists_threads(read))
        })
        .map(|run| format!("{} steps: {}", run.steps, run.sql))
        .collect();
    assert!(offenders.is_empty(), "{offenders:#?}");
}

#[test]
fn read_bounds_of_a_thread_without_a_plan_do_not_walk_its_runs() {
    let steps = [10, 2_000].map(|count| {
        let mut conn = umcode_db(&[("t", "1", &lineage("t", None, "", ""))]);
        conn.execute_batch(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})
             INSERT INTO orchestration_v2_projection_runs
               (run_id, thread_id, ordinal, provider, status, requested_at, payload_json)
             SELECT 'r' || i, 't', i, 'claude', 'completed', '1', '{{}}' FROM n;"
        ))
        .unwrap();
        let (_, runs) = traced(&mut conn, |conn| {
            let main = Reader::new(conn);
            let todos = read_todos(None, Some(&main), "t", AgentSlot::Root).unwrap();
            let plan = read_proposed_plan(&main, "t").unwrap();
            assert!(todos.todos.is_empty() && plan.turn.is_none());
        });
        let plans: Vec<i32> = runs
            .iter()
            .filter(|run| run.sql.contains("orchestration_v2_projection_plans"))
            .map(|run| run.steps)
            .collect();
        assert!(!plans.is_empty());
        plans.iter().sum::<i32>()
    });
    assert_eq!(steps[0], steps[1]);
    assert!(steps[1] < 200, "{steps:?}");
}

#[test]
fn read_bounds_of_hidden_rows_end_at_the_window() {
    for (role, streaming) in [("'system'", "0"), ("'assistant'", "1")] {
        let steps = [2_000, 5_000].map(|count| {
            let mut conn = one_thread(count, role, streaming);
            let schema = Schema::load(&conn).unwrap();
            let (listed, listing_runs) = traced(&mut conn, listing);
            assert_eq!(listed.threads[0].message_count, count as u32);
            let (loaded, loader_runs) = traced(&mut conn, |conn| {
                load_one_thread(&Reader::new(conn), &schema, "t", &share(40)).unwrap()
            });
            assert!(loaded.turns.is_empty());
            [listing_runs, loader_runs].map(|runs| {
                let reads = runs.iter().filter(|run| run.reads_messages());
                reads.map(|run| run.steps).sum::<i32>()
            })
        });
        assert_eq!(steps[0], steps[1], "{role}: [listing, loader]");
        for sum in steps[1] {
            assert!(sum > 0 && sum <= 50 * 1_001, "{role}: {sum}");
        }
    }
}

#[test]
fn read_bounds_of_the_latest_plan_do_not_walk_older_runs() {
    let steps = [10, 2_000].map(|count| {
        let mut conn = umcode_db(&[("t", "1", &lineage("t", None, "", ""))]);
        conn.execute_batch(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})
             INSERT INTO orchestration_v2_projection_runs
               (run_id, thread_id, ordinal, provider, status, requested_at, payload_json)
             SELECT 'r' || i, 't', i, 'claude', 'completed', '1', '{{}}' FROM n;
             INSERT INTO orchestration_v2_projection_plans
               (plan_id, thread_id, run_id, node_id, kind, status, payload_json)
             VALUES ('p', 't', 'r{count}', 'n', 'proposed_plan', 'active', '{{\"markdown\":\"go\"}}');"
        ))
        .unwrap();
        let (plan, runs) = traced(&mut conn, |conn| {
            read_proposed_plan(&Reader::new(conn), "t").unwrap()
        });
        assert_eq!(plan.turn.unwrap().text, "go");
        runs.iter().map(|run| run.steps).sum::<i32>()
    });
    assert_eq!(steps[0], steps[1]);
}
