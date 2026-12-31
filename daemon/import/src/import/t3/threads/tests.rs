// SPDX-License-Identifier: AGPL-3.0-only

mod hidden;

use std::collections::HashMap;

use rusqlite::Connection;

use super::super::assemble::Fork;
use super::super::family::Family;
use super::super::fork_db::ForkShape;
use super::super::raw::TurnShare;
use super::super::tests::logs::logged;
use super::super::tests::{lineage, umcode_db};
use super::super::turns::load_one_thread;
use super::*;
use crate::import::snapshots::LoadedThreadTurns;

/// A JWT cut before its second dot no longer looks like one.
fn token() -> String {
    format!("eyJhbGciOiJIUzI1NiJ9.{}", "eyJzdWIi".repeat(10_000))
}

fn candidates(conn: &Connection) -> (Vec<MigrationThread>, String) {
    let (found, log) = read(conn, None);
    (found.threads.into_iter().map(|c| c.thread).collect(), log)
}

/// Lists `conn` with the family index of a real scan.
fn read(conn: &Connection, fork: Option<&Connection>) -> (Candidates, String) {
    let schema = Schema::load(conn).unwrap();
    logged(|| {
        let main = Reader::new(conn);
        let members = fork.map(|fork| Reader::beside(fork, &main));
        let shape = ForkShape {
            member_links: true,
            ..ForkShape::default()
        };
        let fork = members.as_ref().map(|reader| Fork { reader, shape });
        let family = Family::read(&main, &schema, fork.as_ref());
        let cx = Source {
            main: &main,
            schema: &schema,
            fork,
            family: &family,
        };
        read_candidates(&cx, &HashMap::new()).unwrap()
    })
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

fn add_row(conn: &Connection, at: usize, role: &str, streaming: bool, text: &str) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
         VALUES ('r' || ?1, 't', ?2, ?3, printf('%06d', ?1), '1', json_object('text', ?4))",
        (at as i64, role, streaming, text),
    )
    .unwrap();
}

fn root(conn: &Connection, share: &TurnShare) -> (LoadedThreadTurns, String) {
    let schema = Schema::load(conn).unwrap();
    logged(|| load_one_thread(&Reader::new(conn), &schema, "t", share).unwrap())
}

fn texts(loaded: &LoadedThreadTurns) -> Vec<&str> {
    loaded.turns.iter().map(|turn| turn.text.as_str()).collect()
}

#[test]
fn the_earlier_count_is_exact_around_the_turn_limit_and_without_any_turns() {
    for (count, turns, earlier) in [(2, 3, 0), (3, 3, 0), (4, 3, 1), (5, 3, 2), (4, 0, 4)] {
        let conn = umcode_db(&[("t", "1", &lineage("t", None, "", ""))]);
        add_many_messages(&conn, count);
        let (loaded, log) = root(&conn, &share(turns));
        assert_eq!(loaded.truncated_earlier, earlier, "{count} of {turns}");
        assert_eq!(loaded.turns.len(), count.min(turns));
        assert_eq!(log.contains("umcode_root_messages_capped"), earlier > 0);
    }
}

#[test]
fn a_turn_over_the_byte_share_ends_the_read_even_if_an_older_one_would_fit() {
    let conn = umcode_db(&[("t", "1", &lineage("t", None, "", ""))]);
    for (at, text) in [(1, "a"), (2, "too long"), (3, "bb"), (4, "cc")] {
        add_row(&conn, at, "user", false, text);
    }
    let share = TurnShare {
        turns: 10,
        bytes: 6,
    };
    let (loaded, log) = root(&conn, &share);
    assert_eq!(texts(&loaded), ["bb", "cc"]);
    assert_eq!(loaded.truncated_earlier, 2);
    assert!(log.contains("umcode_root_bytes_capped"), "{log}");
}

#[test]
fn hidden_rows_between_messages_take_no_turn_and_only_older_ones_are_counted() {
    let conn = umcode_db(&[("t", "1", &lineage("t", None, "", ""))]);
    for (at, role, streaming, text) in [
        (1, "system", false, "s1"),
        (2, "user", false, "one"),
        (3, "system", false, "s2"),
        (4, "assistant", false, "two"),
        (5, "assistant", true, "live"),
        (6, "user", false, "three"),
        (7, "system", false, "s3"),
    ] {
        add_row(&conn, at, role, streaming, text);
    }
    let (all, log) = root(&conn, &share(3));
    assert_eq!(texts(&all), ["one", "two", "three"]);
    assert_eq!(all.truncated_earlier, 0);
    assert!(!log.contains("umcode_"), "{log}");

    let (cut, _) = root(&conn, &share(2));
    assert_eq!(texts(&cut), ["two", "three"]);
    assert_eq!(cut.truncated_earlier, 2, "\"one\" and the older system row");
}

#[test]
fn the_preview_and_the_loader_agree_on_how_many_hidden_rows_are_read() {
    let old = "INSERT INTO projection_thread_messages
        (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
        VALUES ('old', 't', 'user', 'from v1', 0, '1', '1')";
    for (hidden, oldest, listed, earlier) in [
        (1_000, None, 0, 0),
        (1_001, None, 1_001, 1),
        (1_000, Some("first"), 1_001, 0),
        (1_001, Some("first"), 1_002, 1),
    ] {
        let conn = umcode_db(&[("t", "1", &lineage("t", None, "", ""))]);
        if let Some(text) = oldest {
            add_row(&conn, 0, "user", false, text);
        }
        for at in 1..=hidden {
            add_row(&conn, at, "system", false, "x");
        }
        assert_eq!(candidates(&conn).0[0].message_count, listed);
        let (loaded, log) = root(&conn, &share(3));
        assert_eq!(loaded.truncated_earlier, earlier, "{hidden} {oldest:?}");
        let read = oldest.filter(|_| hidden == 1_000);
        assert_eq!(texts(&loaded), Vec::from_iter(read));
        let spent = "reason=\"umcode_hidden_messages_window\" query=\"messages_v2\" count=1";
        assert_eq!(log.contains(spent), hidden == 1_001, "{log}");

        conn.execute(old, []).unwrap();
        let falls_back = listed == 0;
        assert_eq!(candidates(&conn).0[0].message_count, listed.max(1));
        let (loaded, _) = root(&conn, &share(3));
        assert_eq!(texts(&loaded).contains(&"from v1"), falls_back);
    }
}

#[test]
fn the_text_of_a_message_past_the_limit_is_never_loaded_in_either_order() {
    let by_rowid = "DROP INDEX orchestration_v2_projection_messages_thread_created_idx;
        CREATE INDEX by_thread ON orchestration_v2_projection_messages(thread_id);";
    for index in ["", by_rowid] {
        let conn = umcode_db(&[("t", "1", &lineage("t", None, "", ""))]);
        conn.execute_batch(index).unwrap();
        add_row(&conn, 1, "user", false, &"x".repeat(1024 * 1024));
        add_row(&conn, 2, "assistant", false, "small");
        add_row(&conn, 3, "user", false, "new");
        // Loading a longer value than this fails the statement.
        conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, 100_000)
            .unwrap();
        for (turns, kept) in [(2, vec!["small", "new"]), (0, vec![])] {
            let (loaded, _) = root(&conn, &share(turns));
            assert_eq!(texts(&loaded), kept);
            assert_eq!(loaded.truncated_earlier, 3 - turns);
        }
        let schema = Schema::load(&conn).unwrap();
        assert!(load_one_thread(&Reader::new(&conn), &schema, "t", &share(3)).is_err());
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
    for title in [
        " ",
        secret,
        token().as_str(),
        "<external_umcode_orchestration>meta</external_umcode_orchestration>",
    ] {
        conn.execute(
            "UPDATE orchestration_v2_projection_threads SET title = ?1",
            [title],
        )
        .unwrap();
        let (found, _) = candidates(&conn);
        assert_eq!(found[0].title, "Untitled thread");
        assert_eq!(found[0].detail, "claude · [redacted] · 0 messages");
    }
    conn.execute(
        "UPDATE orchestration_v2_projection_threads SET title = ?1",
        ["<system-reminder>x</system-reminder><user_request>Clean title</user_request>"],
    )
    .unwrap();
    assert_eq!(candidates(&conn).0[0].title, "Clean title");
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
               '{"lineage":{"rootThreadId":"s' || i || '","workflowStep":true}}' FROM n;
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
