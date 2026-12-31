// SPDX-License-Identifier: AGPL-3.0-only

mod family;

use std::collections::HashMap;

use rusqlite::Connection;

use akort_daemon_kernel::test_support::TempDir;

use super::super::assemble::{Source, list};
use super::super::family::Family;
use super::super::raw::TurnShare;
use super::super::schema::Schema;
use super::super::sqlite::open_sqlite_readonly;
use super::super::tests::logs::logged;
use super::super::threads::{count_thread_messages, read_candidates};
use super::super::turns::load_one_thread;
use super::*;
use crate::import::snapshots::T3_DB;
use crate::import::test_support::{UMCODE_FORK_SQL, UMCODE_MAIN_SQL};

const V1_MESSAGES_M005: &str = "CREATE TABLE projection_thread_messages (
      message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, turn_id TEXT, role TEXT NOT NULL,
      text TEXT NOT NULL, is_streaming INTEGER NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL
    );
    CREATE INDEX idx_projection_thread_messages_thread_created
      ON projection_thread_messages(thread_id, created_at);";
const V2_MESSAGES_M055: &str = "CREATE TABLE orchestration_v2_projection_messages (
      message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT, node_id TEXT,
      role TEXT NOT NULL, streaming INTEGER NOT NULL, created_at TEXT NOT NULL,
      updated_at TEXT NOT NULL, payload_json TEXT NOT NULL
    );
    CREATE INDEX orchestration_v2_projection_messages_thread_created_idx
      ON orchestration_v2_projection_messages(thread_id, created_at, message_id);";

fn db(sql: &str) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(sql).unwrap();
    conn
}

fn add_v2_thread(conn: &Connection, id: &str) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
           default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
         VALUES (?1, 'p', 'Title', 'claude', 'full', 'default', '1', '1', '{\"lineage\":{}}')",
        [id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
         VALUES ('m-' || ?1, ?1, 'user', 0, '1', '1', '{\"text\":\"hi\"}')",
        [id],
    )
    .unwrap();
}

fn listed(conn: &Connection) -> Result<Vec<String>, Rejection> {
    let schema = Schema::load(conn).unwrap();
    let main = Reader::new(conn);
    let cx = Source {
        main: &main,
        schema: &schema,
        fork: None,
        family: &Family::read(&main, &schema, None),
    };
    let listing = list(&cx, read_candidates(&cx, &HashMap::new())?)?;
    Ok(listing.threads.into_iter().map(|t| t.thread_id).collect())
}

fn text(row: &Row<'_>) -> rusqlite::Result<String> {
    row.get(0)
}

fn list_ids(reader: &Reader<'_>, sql: &str) -> Result<Vec<String>, ReadError> {
    let mut ids = Vec::new();
    reader.list_threads_until(query(sql), &[], |row| {
        ids.push(text(row)?);
        Ok(true)
    })?;
    Ok(ids)
}

fn query<'a>(sql: &'a str) -> Query<'a> {
    Query { name: "probe", sql }
}

#[test]
fn a_statement_runs_only_with_an_index_and_a_refusal_is_logged_once() {
    let conn = db(UMCODE_MAIN_SQL);
    add_v2_thread(&conn, "t");
    let reader = Reader::new(&conn);
    let by_root = |otherwise: &str| {
        format!(
            "SELECT thread_id FROM orchestration_v2_projection_threads
             WHERE CASE WHEN json_valid(payload_json)
               THEN json_extract(payload_json, '$.lineage.rootThreadId') {otherwise} END = ?1"
        )
    };
    assert_eq!(
        reader.rows(query(&by_root("")), &[&"t"], text),
        Ok(Vec::new())
    );

    let ((), log) = logged(|| {
        for _ in 0..2 {
            assert_eq!(
                reader.rows(query(&by_root("ELSE NULL")), &[&"t"], text),
                Err(ReadError::NoIndex("probe"))
            );
        }
    });
    assert_eq!(log.matches("umcode_query_refused").count(), 1, "{log}");
    assert!(log.contains("probe"), "{log}");

    let count = "SELECT thread_id FROM orchestration_v2_projection_messages WHERE thread_id = ?1";
    assert_eq!(
        reader.one(query(count), &[&"t"], text),
        Ok(Some("t".into()))
    );
    conn.execute_batch(
        "DROP INDEX orchestration_v2_projection_messages_thread_created_idx;
         DROP INDEX orchestration_v2_projection_messages_latest_user_idx;",
    )
    .unwrap();
    assert_eq!(
        Reader::new(&conn).one(query(count), &[&"t"], text),
        Err(ReadError::NoIndex("probe"))
    );
}

#[test]
fn only_a_thread_list_scans_and_only_its_own_table_at_the_top_level() {
    let conn = db(UMCODE_MAIN_SQL);
    add_v2_thread(&conn, "t");
    let reader = Reader::new(&conn);
    let list = "SELECT thread_id FROM orchestration_v2_projection_threads";
    assert_eq!(list_ids(&reader, list), Ok(vec!["t".into()]));
    let refused = Err(ReadError::NoIndex("probe"));
    assert_eq!(reader.rows(query(list), &[], text), refused);
    for sql in [
        "SELECT subagent_id FROM orchestration_v2_projection_subagents".to_owned(),
        format!(
            "{list} t WHERE EXISTS (SELECT 1 FROM orchestration_v2_projection_subagents s WHERE s.updated_at = t.updated_at)"
        ),
        format!(
            "{list} WHERE EXISTS (SELECT 1 FROM projection_threads WHERE title = orchestration_v2_projection_threads.title)"
        ),
        "SELECT v.thread_id FROM projection_threads, orchestration_v2_projection_threads v"
            .to_owned(),
    ] {
        assert_eq!(list_ids(&reader, &sql), refused, "{sql}");
    }
}

#[test]
fn an_automatic_index_counts_as_a_scan_and_a_constant_row_does_not() {
    let plan = |details: &[(i64, &str)]| {
        let rows: Vec<_> = details.iter().map(|(p, d)| (*p, (*d).to_owned())).collect();
        classify(&rows)
    };
    assert_eq!(plan(&[(0, "SCAN CONSTANT ROW")]), Shape::Indexed);
    assert_eq!(plan(&[(0, "SCAN CONSTANT ROWS")]), Shape::Refused);
    assert_eq!(
        plan(&[(0, "SEARCH b USING AUTOMATIC COVERING INDEX (x=?)")]),
        Shape::Refused
    );
    assert_eq!(
        plan(&[
            (0, "SCAN projection_threads"),
            (0, "SCAN projection_threads")
        ]),
        Shape::Refused
    );

    let conn = db("CREATE TABLE a (id TEXT PRIMARY KEY, x TEXT); CREATE TABLE b (x TEXT, y TEXT);");
    let reader = Reader::new(&conn);
    // SQLite calls this read of the whole table a search.
    assert_eq!(
        reader.rows(query("SELECT max(y) FROM b WHERE x = ?1"), &[&"1"], |_| Ok(
            ()
        )),
        Err(ReadError::NoIndex("probe"))
    );
    assert_eq!(
        reader.rows(
            query("SELECT b.y FROM a CROSS JOIN b ON b.x = a.x WHERE a.id = ?1"),
            &[&"1"],
            text
        ),
        Err(ReadError::NoIndex("probe"))
    );
    assert_eq!(
        reader.one(query("SELECT 'x'"), &[], text),
        Ok(Some("x".into()))
    );
}

#[test]
fn the_budget_stops_at_its_row_and_byte_limits_but_not_for_content() {
    let conn = db(
        "CREATE TABLE t (id TEXT, n INTEGER, body TEXT); CREATE INDEX t_id ON t(id);
         INSERT INTO t VALUES ('a', 1, '12345'), ('a', 2, '12345'), ('a', 3, '12345');",
    );
    let sql = "SELECT body FROM t WHERE id = ?1";
    let three = Ok(vec!["12345".to_owned(); 3]);
    for (rows, bytes, fits) in [(3, 15, true), (2, 15, false), (3, 14, false)] {
        let reader = Reader::with_limits(
            &conn,
            Limits {
                rows,
                bytes,
                ..Limits::DEFAULT
            },
        );
        let (read, log) = logged(|| reader.rows(query(sql), &[&"a"], text));
        assert_eq!(
            read,
            if fits {
                three.clone()
            } else {
                Err(ReadError::Budget)
            }
        );
        assert_eq!(log.contains("umcode_read_budget"), !fits, "{log}");
        if !fits {
            assert_eq!(
                reader.one(query(sql), &[&"a"], text),
                Err(ReadError::Budget)
            );
        }
        assert_eq!(reader.content_rows(query(sql), &[&"a"], text), three);
    }
}

#[test]
fn message_presence_is_indexed_on_the_first_v1_and_v2_schemas() {
    let v1 = db(V1_MESSAGES_M005);
    v1.execute_batch(
        "INSERT INTO projection_thread_messages VALUES
           ('m1', 't', NULL, 'user', 'hi', 0, '1', '1'), ('m2', 'sys', NULL, 'system', 'x', 0, '1', '1');",
    )
    .unwrap();
    let v2 = db(V2_MESSAGES_M055);
    v2.execute_batch(
        "INSERT INTO orchestration_v2_projection_messages VALUES
           ('m1', 't', NULL, NULL, 'user', 0, '1', '1', '{}'), ('m2', 'sys', NULL, NULL, 'system', 0, '1', '1', '{}');",
    )
    .unwrap();
    for conn in [v1, v2] {
        let schema = Schema::load(&conn).unwrap();
        let reader = Reader::new(&conn);
        for (id, count) in [("t", 1), ("sys", 0), ("none", 0)] {
            assert_eq!(count_thread_messages(&reader, &schema, id).unwrap(), count);
        }
        assert_eq!(listed(&conn).unwrap(), ["t"]);
    }
}

#[test]
fn every_existing_read_is_indexed_on_the_real_schema() {
    let conn = db(UMCODE_MAIN_SQL);
    add_v2_thread(&conn, "t");
    let (loaded, log) = logged(|| {
        assert_eq!(listed(&conn).unwrap(), ["t"]);
        let schema = Schema::load(&conn).unwrap();
        let share = TurnShare {
            turns: 10,
            bytes: usize::MAX,
        };
        load_one_thread(&Reader::new(&conn), &schema, "t", &share).unwrap()
    });
    assert_eq!(loaded.turns.len(), 1);
    assert!(!log.contains("umcode_"), "{log}");

    let fork = db(UMCODE_FORK_SQL);
    let active = "SELECT title FROM fork_orch_plans WHERE root_thread_id = ?1 AND state = 'active'";
    assert_eq!(
        Reader::new(&fork).one(query(active), &[&"t"], text),
        Ok(None)
    );
}

#[test]
fn a_missing_index_degrades_visibly_and_missing_message_indexes_reject() {
    let conn = db(UMCODE_MAIN_SQL);
    add_v2_thread(&conn, "t");
    conn.execute_batch(
        "DROP INDEX orchestration_v2_projection_subagents_child_thread_idx;
         DROP INDEX orchestration_v2_projection_provider_sessions_thread_idx;",
    )
    .unwrap();
    let (ids, log) = logged(|| listed(&conn));
    assert_eq!(ids.unwrap(), ["t"]);
    assert!(log.contains("query=\"provider_session\""), "{log}");

    conn.execute_batch(
        "DROP INDEX orchestration_v2_projection_messages_thread_created_idx;
         DROP INDEX orchestration_v2_projection_messages_latest_user_idx;",
    )
    .unwrap();
    let rejection = listed(&conn).unwrap_err();
    let provider = rejection.issue().provider.as_ref().expect("reason");
    assert!(provider.reason_code.contains("no message index"));
}

#[test]
fn an_id_over_the_limit_skips_its_row_and_is_never_cut() {
    let longest = "é".repeat(MAX_ID_BYTES / 2);
    let over = "é".repeat(MAX_ID_BYTES / 2 + 1);
    let far_over = "a".repeat(5_000);
    let conn = db(UMCODE_MAIN_SQL);
    let messages = db(V2_MESSAGES_M055);
    for id in ["z", &longest, &over, &far_over, &format!("{far_over}b")] {
        add_v2_thread(&conn, id);
        messages
            .execute(
                "INSERT INTO orchestration_v2_projection_messages VALUES
                   ('m-' || ?1, ?1, NULL, NULL, 'user', 0, '1', '1', '{}')",
                [id],
            )
            .unwrap();
    }
    for source in [conn, messages] {
        let (ids, log) = logged(|| listed(&source));
        assert_eq!(ids.unwrap(), ["z", longest.as_str()]);
        assert!(log.contains("umcode_id_too_long"), "{log}");
    }
}

const PRESENCE: &str = "SELECT 1 FROM orchestration_v2_projection_messages
    WHERE thread_id = ?1 AND lower(role) IN ('user', 'assistant') AND COALESCE(streaming, 0) = 0 LIMIT 1";
const SUBAGENTS: &str = "SELECT subagent_id FROM orchestration_v2_projection_subagents
    WHERE thread_id = ?1 ORDER BY started_at, subagent_id LIMIT 2001";

/// One thread owns nearly all rows and `ANALYZE` has recorded that.
fn analyzed_sql() -> String {
    format!(
        "{UMCODE_MAIN_SQL}
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
         INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
         SELECT 'm' || i, iif(i = 7, 'rare', 'common'), 'user', 0, i, i, '{{}}' FROM n;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)
         INSERT INTO orchestration_v2_projection_subagents
           (subagent_id, thread_id, parent_node_id, provider, origin, status, updated_at, payload_json)
         SELECT 's' || i, 'common', 'n', 'p', 'o', 'done', '1', '{{}}' FROM n;
         ANALYZE;"
    )
}

#[test]
fn a_plan_does_not_depend_on_the_bound_value() {
    let conn = db(&analyzed_sql());
    let plan = |id: &str| {
        let reader = Reader::new(&conn);
        reader.shape(PRESENCE, &[&id]).unwrap()
    };
    assert_eq!(plan("rare"), plan("common"));
    for order in [["rare", "common"], ["common", "rare"]] {
        let reader = Reader::new(&conn);
        let results = order.map(|id| {
            let read = reader.content_one(query(PRESENCE), &[&id], |_| Ok(()));
            let stmt = conn.prepare_cached(PRESENCE).unwrap();
            assert_eq!(stmt.reset_status(StatementStatus::FullscanStep), 0, "{id}");
            read.is_ok()
        });
        assert_eq!(results[0], results[1], "{order:?}");
    }
}

#[test]
fn an_analyzed_source_with_one_huge_thread_is_read_through_its_indexes() {
    let (state, source) = (
        TempDir::new("reader-stat-state"),
        TempDir::new("reader-stat"),
    );
    let root = std::fs::canonicalize(&source.0).unwrap();
    let seed = Connection::open(root.join(T3_DB)).unwrap();
    seed.execute_batch(&analyzed_sql()).unwrap();
    seed.close().unwrap();
    for order in [["rare", "common"], ["common", "rare"]] {
        let opened = open_sqlite_readonly(&root, true, &state.0).unwrap();
        let reader = Reader::new(&opened.conn);
        for id in order {
            let found = reader.content_one(query(PRESENCE), &[&id], |_| Ok(()));
            assert_eq!(found, Ok(Some(())), "{id}");
            let children = reader.rows(query(SUBAGENTS), &[&id], text).unwrap();
            assert_eq!(children.len(), if id == "common" { 500 } else { 0 });
        }
        for sql in [PRESENCE, SUBAGENTS] {
            let stmt = opened.conn.prepare_cached(sql).unwrap();
            assert_eq!(stmt.get_status(StatementStatus::FullscanStep), 0, "{sql}");
        }
    }
}

#[test]
fn an_indexed_statement_that_returns_nothing_stops_at_the_step_limit() {
    let (state, source) = (
        TempDir::new("reader-step-state"),
        TempDir::new("reader-step"),
    );
    let root = std::fs::canonicalize(&source.0).unwrap();
    let seed = Connection::open(root.join(T3_DB)).unwrap();
    seed.execute_batch(
        "CREATE TABLE t (id TEXT, n INTEGER); CREATE INDEX t_id ON t(id, n);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 6000)
         INSERT INTO t SELECT 'a', i FROM n;",
    )
    .unwrap();
    seed.close().unwrap();
    let opened = open_sqlite_readonly(&root, true, &state.0).unwrap();
    let endless =
        "SELECT 'x' FROM t a CROSS JOIN t b ON b.id = a.id WHERE a.id = ?1 AND a.n + b.n < 0";
    let small = "SELECT id FROM t WHERE id = ?1 AND n = 1";
    let reader = Reader::new(&opened.conn);
    let ((), log) = logged(|| {
        for _ in 0..2 {
            let read = reader.content_one(query(endless), &[&"a"], text);
            assert_eq!(read, Err(ReadError::Budget));
        }
        assert_eq!(
            reader.one(query(small), &[&"a"], text),
            Ok(Some("a".into()))
        );
    });
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(log.contains("umcode_statement_budget"), "{log}");
    let (_, steps) = log.split_once(" steps=").unwrap();
    let steps: u64 = steps.split_whitespace().next().unwrap().parse().unwrap();
    assert!(steps < Limits::DEFAULT.statement_steps + 10_000, "{steps}");
}

#[test]
fn step_limits_cover_the_outline_as_a_whole_and_leave_the_thread_list_its_own() {
    let mut conn = db(&analyzed_sql());
    meter(&mut conn).unwrap();
    let count = "SELECT CAST(COUNT(*) AS TEXT) FROM orchestration_v2_projection_subagents WHERE thread_id = ?1";
    let limits = Limits {
        outline_steps: 5_000,
        statement_steps: 4_000,
        list_steps: 10_000_000,
        ..Limits::DEFAULT
    };
    let reader = Reader::with_limits(&conn, limits);
    let ((), log) = logged(|| {
        let read = |sql: &str| reader.rows(query(sql), &[&"common"], text).map(|_| ());
        let results: Vec<_> = (0..8).map(|_| read(count)).collect();
        let fits = results.iter().take_while(|read| read.is_ok()).count();
        assert!((1..8).contains(&fits), "{fits}");
        assert!(
            results[fits..]
                .iter()
                .all(|read| *read == Err(ReadError::Budget))
        );
        assert_eq!(read("SELECT 'x' WHERE ?1 = ?1"), Err(ReadError::Budget));
        let content = reader.content_one(query(count), &[&"common"], text);
        assert_eq!(content, Ok(Some("500".into())));
    });
    assert_eq!(log.matches("umcode_read_budget").count(), 1, "{log}");
    assert_eq!(log.lines().count(), 1, "{log}");

    conn.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
         INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
           default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
         SELECT 't' || i, 'p', 'T', 'claude', 'full', 'default', '1', '1', '{}' FROM n;",
    )
    .unwrap();
    let list = "SELECT thread_id FROM orchestration_v2_projection_threads";
    let reader = Reader::with_limits(&conn, limits);
    assert_eq!(list_ids(&reader, list).unwrap().len(), 2_000);
    let small = Limits {
        list_steps: 4_000,
        ..limits
    };
    let reader = Reader::with_limits(&conn, small);
    assert_eq!(list_ids(&reader, list), Err(ReadError::Budget));
}

#[test]
fn a_connection_without_a_step_check_is_reported() {
    let conn = db(&analyzed_sql());
    let children =
        "SELECT subagent_id FROM orchestration_v2_projection_subagents WHERE thread_id = ?1";
    let reader = Reader::new(&conn);
    let (read, log) = logged(|| reader.rows(query(children), &[&"common"], text));
    assert_eq!(read.map(|rows| rows.len()), Ok(500));
    assert!(log.contains("umcode_reader_unmetered"), "{log}");
}
