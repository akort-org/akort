// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use rusqlite::Connection;

use super::super::schema::Schema;
use super::super::tests::logs::logged;
use super::super::threads::{count_thread_messages, read_threads};
use super::super::turns::load_one_thread;
use super::*;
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
    let threads = read_threads(&Reader::new(conn), &schema, &HashMap::new())?;
    Ok(threads.into_iter().map(|t| t.thread_id).collect())
}

fn text(row: &Row<'_>) -> rusqlite::Result<String> {
    row.get(0)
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
    assert_eq!(
        reader.list_threads(query(list), &[], text),
        Ok(vec!["t".into()])
    );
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
        assert_eq!(
            reader.list_threads(query(&sql), &[], text),
            refused,
            "{sql}"
        );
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
        let reader = Reader::with_budget(&conn, rows, bytes);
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
        load_one_thread(&Reader::new(&conn), &schema, "t", 10).unwrap()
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
    for name in ["threads_v2", "provider_session"] {
        assert!(log.contains(&format!("query=\"{name}\"")), "{name}: {log}");
    }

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
