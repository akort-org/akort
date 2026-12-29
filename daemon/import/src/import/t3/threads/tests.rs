// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use rusqlite::Connection;

use super::super::raw::TurnShare;
use super::super::tests::logs::logged;
use super::super::tests::{lineage, umcode_db};
use super::super::turns::load_one_thread;
use super::*;

/// A JWT cut before its second dot no longer looks like one.
fn token() -> String {
    format!("eyJhbGciOiJIUzI1NiJ9.{}", "eyJzdWIi".repeat(10_000))
}

fn candidates(conn: &Connection) -> (Vec<MigrationThread>, String) {
    let schema = Schema::load(conn).unwrap();
    let (found, log) =
        logged(|| read_candidates(&Reader::new(conn), &schema, &HashMap::new()).unwrap());
    (found.threads.into_iter().map(|c| c.thread).collect(), log)
}

fn share(turns: usize) -> TurnShare {
    TurnShare {
        turns,
        bytes: usize::MAX,
    }
}

fn add_message(conn: &Connection, id: &str, payload: &str) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
         VALUES (?1, 't', 'user', 0, ?1, ?1, ?2)",
        [id, payload],
    )
    .unwrap();
}

fn add_many_messages(conn: &Connection, count: usize) {
    conn.execute_batch(&format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})
           INSERT INTO orchestration_v2_projection_messages
             (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
           SELECT 'm' || i, 't', 'user', 0, printf('%06d', i), '1', '{{\"text\":\"q\"}}' FROM n;"
    ))
    .unwrap();
}

#[test]
fn a_count_is_exact_up_to_the_limit_and_only_a_lower_bound_after_it() {
    for (count, detail, earlier, note) in [
        (10_000, "10000 messages", 9_997, None),
        (
            10_001,
            "more than 10000 messages",
            0,
            Some("More than 9997 earlier messages not imported."),
        ),
        (
            10_500,
            "more than 10000 messages",
            0,
            Some("More than 9997 earlier messages not imported."),
        ),
    ] {
        let conn = umcode_db(&[("t", "1", &lineage("t", None, "", ""))]);
        add_many_messages(&conn, count);
        let (found, _) = candidates(&conn);
        assert_eq!(found[0].detail, format!("claude · {detail}"));
        let schema = Schema::load(&conn).unwrap();
        let loaded = load_one_thread(&Reader::new(&conn), &schema, "t", &share(3)).unwrap();
        assert_eq!(loaded.truncated_earlier, earlier, "{count}");
        assert_eq!(loaded.turns.len(), 3 + usize::from(note.is_some()));
        let last = loaded.turns.last().unwrap();
        assert_eq!((last.role == "system").then_some(last.text.as_str()), note);
    }
}

#[test]
fn root_bodies_are_cut_in_sqlite_and_unreadable_ones_are_told_from_the_turn_limit() {
    let conn = umcode_db(&[("t", "1", &lineage("t", None, "", ""))]);
    let text = |text: &str| serde_json::json!({ "text": text }).to_string();
    add_message(&conn, "1", &text("first"));
    add_message(&conn, "2", &text(&token()));
    add_message(&conn, "3", &text(&"word ".repeat(20_000)));
    add_message(&conn, "4", &text(&"x".repeat(4 * 1024 * 1024)));
    add_message(&conn, "5", "not json");
    add_message(&conn, "6", "[1]");
    let schema = Schema::load(&conn).unwrap();
    let (loaded, log) =
        logged(|| load_one_thread(&Reader::new(&conn), &schema, "t", &share(5)).unwrap());
    assert_eq!(loaded.truncated_earlier, 1);
    let [cut, long, note] = loaded.turns.as_slice() else {
        panic!("{}", loaded.turns.len());
    };
    assert!(!cut.fully_scrubbed, "half a token is never proven clean");
    assert!(long.fully_scrubbed && long.text.ends_with("word") && long.text.len() < 64 * 1024);
    assert_eq!(note.role, "system");
    assert_eq!(note.text, "3 messages could not be read, so not imported.");
    assert!(log.contains("unreadable=3 shortened=2 read=5"), "{log}");
}

#[test]
fn a_blank_cut_or_id_title_gets_a_neutral_name_and_the_detail_is_scrubbed() {
    let secret = "ghp_abcdefghijklmnop1234";
    let selection = format!(r#"{{"modelSelection":{{"model":"{secret}"}}}}"#);
    let conn = umcode_db(&[(secret, "1", &selection)]);
    for title in [" ", secret, token().as_str()] {
        conn.execute(
            "UPDATE orchestration_v2_projection_threads SET title = ?1",
            [title],
        )
        .unwrap();
        let (found, _) = candidates(&conn);
        assert_eq!(found[0].title, "Untitled thread");
        assert_eq!(found[0].detail, "claude · [redacted] · 0 messages");
    }
    let messages = Connection::open_in_memory().unwrap();
    messages
        .execute_batch(
            "CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT);
             CREATE INDEX by_thread ON projection_thread_messages(thread_id);
             INSERT INTO projection_thread_messages VALUES ('m', 'raw-id', 'user');",
        )
        .unwrap();
    assert_eq!(candidates(&messages).0[0].title, "Untitled thread");
}

#[test]
fn an_over_long_id_with_a_nul_does_not_stop_the_message_only_walk() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_thread_messages (message_id INTEGER PRIMARY KEY, thread_id TEXT, role TEXT);
         CREATE INDEX by_thread ON projection_thread_messages(thread_id);
         INSERT INTO projection_thread_messages (thread_id, role) VALUES ('a', 'user'),
           ('b' || char(0) || printf('%.*c', 600, 'x'), 'user'),
           ('b' || char(0) || printf('%.*c', 600, 'x'), 'user'),
           ('b' || char(0) || printf('%.*c', 600, 'y'), 'user'), ('c', 'user'), (x'ff', 'user');",
    )
    .unwrap();
    let (found, log) = candidates(&conn);
    let ids: Vec<_> = found.iter().map(|t| t.thread_id.as_str()).collect();
    assert_eq!(ids, ["a", "c"]);
    assert!(
        log.contains("umcode_id_too_long") && log.contains("count=3"),
        "{log}"
    );
}

#[test]
fn a_v1_conversation_comes_before_v2_workflow_steps() {
    let conn = umcode_db(&[]);
    conn.execute_batch(
        r#"WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1200)
             INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
               default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
             SELECT 's' || i, 'p', 'S', 'claude', 'full', 'default', '1', '1',
               '{"lineage":{"rootThreadId":"s","workflowStep":true}}' FROM n;
           INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at)
             VALUES ('old', 'p', 'Old', '1', '1');"#,
    )
    .unwrap();
    let (found, log) = candidates(&conn);
    assert_eq!((found.len(), found[0].thread_id.as_str()), (1_000, "old"));
    assert!(
        log.contains("query=\"threads_v2\" found_at_least=1001 kept=999"),
        "{log}"
    );
}

#[test]
fn v1_selections_are_projected_and_long_names_are_dropped_with_a_warning() {
    let conn = umcode_db(&[]);
    let long = "m".repeat(600);
    for (id, selection) in [
        (
            "a",
            r#"{"instanceId":" ","provider":" codex ","model":"gpt"}"#.to_owned(),
        ),
        ("b", "bare-model".to_owned()),
        ("c", format!(r#"{{"instanceId":"x","model":"{long}"}}"#)),
        (
            "d",
            format!(r#"{{"model":"small","options":"{}"}}"#, "o".repeat(100_000)),
        ),
    ] {
        conn.execute(
            "INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at, model_selection_json)
             VALUES (?1, 'p', 'T', '1', '1', ?2)",
            [id, &selection],
        )
        .unwrap();
    }
    let (found, log) = candidates(&conn);
    let names: Vec<_> = found
        .iter()
        .map(|t| (t.provider.as_deref(), t.model.as_deref()))
        .collect();
    assert_eq!(
        names,
        [
            (Some("codex"), Some("gpt")),
            (None, Some("bare-model")),
            (Some("x"), None),
            (None, Some("small")),
        ]
    );
    assert!(
        log.contains("umcode_id_too_long") && log.contains("count=1"),
        "{log}"
    );
}

#[test]
fn inline_links_from_before_the_link_table_are_reported_once() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        r#"CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY, linked_pull_request_json TEXT);
           INSERT INTO projection_threads VALUES ('a', '{"number":1}'), ('b', '{"number":2}'), ('c', NULL);"#,
    )
    .unwrap();
    let (found, log) = candidates(&conn);
    assert_eq!(found.len(), 3);
    assert_eq!(log.matches("umcode_prs_unsupported").count(), 1, "{log}");
    assert!(log.contains("count=2"), "{log}");

    conn.execute_batch("CREATE TABLE projection_thread_pull_requests (thread_id TEXT PRIMARY KEY)")
        .unwrap();
    assert!(!candidates(&conn).1.contains("umcode_prs_unsupported"));
}

#[test]
fn a_v2_table_without_payloads_is_still_listed() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY);
         INSERT INTO orchestration_v2_projection_threads VALUES ('a');",
    )
    .unwrap();
    assert_eq!(candidates(&conn).0.len(), 1);
}
