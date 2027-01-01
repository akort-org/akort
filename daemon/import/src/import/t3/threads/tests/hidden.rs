// SPDX-License-Identifier: AGPL-3.0-only
//! Children never show up in a thread list, and never use up its room.

use super::super::super::tests::{add_sub, add_threads};
use super::*;
use crate::import::t3::threads::sql::relation_sql;
use crate::import::test_support::UMCODE_FORK_SQL;

const MESSAGES_ONLY: &str = "CREATE TABLE projection_thread_messages
       (message_id INTEGER PRIMARY KEY, thread_id TEXT, role TEXT);
     CREATE INDEX by_thread ON projection_thread_messages(thread_id);";
/// Subagent rows that no index can answer, so nobody knows which threads they name.
const UNREADABLE_SUBS: &str = "DROP TABLE IF EXISTS orchestration_v2_projection_subagents;
     CREATE TABLE orchestration_v2_projection_subagents
       (subagent_id TEXT, thread_id TEXT, child_thread_id TEXT);";

fn top(id: &str) -> String {
    lineage(id, None, "", "")
}

fn db(sql: &str) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(sql).unwrap();
    conn
}

fn members(ids: &[&str]) -> Connection {
    let fork = db(UMCODE_FORK_SQL);
    for id in ids {
        fork.execute(
            "INSERT INTO fork_orch_members
               (thread_id, root_thread_id, parent_thread_id, depth, kind, source, created_at)
             VALUES (?1, 'root', 'root', 1, 'subagent', 'delegate', '1')",
            [id],
        )
        .unwrap();
    }
    fork
}

fn add_v1(conn: &Connection, id: &str) {
    conn.execute(
        "INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at)
         VALUES (?1, 'p', 'T', '1', '1')",
        [id],
    )
    .unwrap();
}

fn say(conn: &Connection, thread: &str) {
    conn.execute(
        "INSERT INTO projection_thread_messages (thread_id, role) VALUES (?1, 'user')",
        [thread],
    )
    .unwrap();
}

fn ids(found: &Candidates) -> Vec<&str> {
    let ids = found.threads.iter().map(|c| c.thread.thread_id.as_str());
    ids.collect()
}

#[test]
fn the_lineage_of_a_row_is_classified_the_same_for_every_reader() {
    let long = |fields: &str| format!("{{\"lineage\":{{{fields}}}}}");
    for (payload, relation) in [
        (top("t"), Some("top")),
        (lineage("t", Some(" "), "", ""), Some("top")),
        (lineage("t", None, " ", ""), Some("top")),
        (
            lineage("t", None, "", ",\"workflowStep\":true"),
            Some("top"),
        ),
        (lineage("r", Some("r"), "fork", ""), Some("fork")),
        (
            lineage("r", Some("r"), "fork", ",\"sideChat\":false"),
            Some("fork"),
        ),
        (
            lineage("r", Some("r"), "fork", ",\"sideChat\":true"),
            Some("side_chat"),
        ),
        (lineage("t", None, "subagent", ""), Some("subagent")),
        (lineage("t", None, "cousin", ""), Some("subagent")),
        (lineage("t", Some("r"), "", ""), Some("subagent")),
        (lineage("r", None, "", ""), Some("subagent")),
        (long("\"parentThreadId\":\"r\""), Some("subagent")),
        (long("\"rootThreadId\":\" \""), None),
        (long("\"rootThreadId\":5"), None),
        (long(""), None),
        ("{}".to_owned(), None),
        ("not json".to_owned(), None),
    ] {
        let conn = umcode_db(&[("t", "1", &payload)]);
        let sql = format!("SELECT {} FROM {V2_THREADS}", relation_sql());
        let found: Option<String> = conn.query_row(&sql, [], |row| row.get(0)).unwrap();
        assert_eq!(found.as_deref(), relation, "{payload}");
    }
}

#[test]
fn every_kind_of_v2_child_is_hidden_and_forks_and_real_threads_stay() {
    let conn = umcode_db(&[
        ("root", "1", &top("root")),
        ("fork", "1", &lineage("root", Some("root"), "fork", "")),
        ("plain", "1", "{}"),
        ("sub", "2", &lineage("root", Some("root"), "subagent", "")),
        ("cousin", "2", &lineage("cousin", None, "cousin", "")),
        ("parent", "2", &lineage("parent", Some("root"), "", "")),
        ("foreign", "2", &lineage("root", None, "", "")),
        (
            "side",
            "2",
            &lineage("root", Some("root"), "fork", ",\"sideChat\":true"),
        ),
        ("thread:delegated-task:a", "2", "{}"),
        ("member", "2", "{}"),
        ("named", "2", &top("named")),
    ]);
    add_sub(&conn, "s1", "root", Some("named"));
    add_sub(&conn, "s2", "root", Some("fork"));
    let fork = members(&["member", "fork"]);
    let (found, log) = read(&conn, Some(&fork));
    assert_eq!(ids(&found), ["fork", "plain", "root"]);
    assert_eq!(found.left, 0);
    assert!(!log.contains("umcode_"), "{log}");
}

#[test]
fn every_kind_of_v1_child_is_hidden_and_real_threads_stay() {
    let conn = umcode_db(&[("root", "1", &top("root"))]);
    for id in ["old", "thread:delegated-task:a", "member", "named"] {
        add_v1(&conn, id);
    }
    add_sub(&conn, "s", "root", Some("named"));
    let fork = members(&["member"]);
    let (found, log) = read(&conn, Some(&fork));
    assert_eq!(ids(&found), ["root", "old"]);
    assert_eq!(found.left, 0);
    assert!(!log.contains("umcode_"), "{log}");
}

#[test]
fn children_known_only_from_messages_are_hidden() {
    let conn = db(MESSAGES_ONLY);
    for id in ["a", "member", "root", "thread:delegated-task:a", "z"] {
        say(&conn, id);
    }
    let fork = members(&["member"]);
    let (found, _) = read(&conn, Some(&fork));
    assert_eq!(ids(&found), ["a", "root", "z"]);
}

#[test]
fn hidden_children_in_front_of_a_real_thread_use_up_no_room() {
    let numbers = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1500)";
    let v2 = umcode_db(&[("root", "1", &top("root"))]);
    v2.execute_batch(&format!(
        r#"{numbers} INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
             default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
           SELECT 'c' || i, 'p', 'C', 'claude', 'full', 'default', '1', '9',
             '{{"lineage":{{"rootThreadId":"root","parentThreadId":"root","relationshipToParent":"subagent"}}}}' FROM n;"#
    ))
    .unwrap();
    let v1 = umcode_db(&[]);
    add_v1(&v1, "root");
    v1.execute_batch(&format!(
        "{numbers} INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at)
           SELECT 'thread:delegated-task:' || i, 'p', 'C', '1', '9' FROM n;"
    ))
    .unwrap();
    let messages = db(MESSAGES_ONLY);
    messages
        .execute_batch(&format!(
            "{numbers} INSERT INTO projection_thread_messages (thread_id, role)
               SELECT 'thread:delegated-task:' || i, 'user' FROM n;"
        ))
        .unwrap();
    say(&messages, "thread:root");
    for (conn, expected) in [(v2, "root"), (v1, "root"), (messages, "thread:root")] {
        let (found, log) = read(&conn, None);
        assert_eq!(ids(&found), [expected]);
        assert_eq!(found.left, 0);
        assert!(!log.contains("capped"), "{log}");
    }
}

#[test]
fn a_thread_that_unread_evidence_could_make_a_child_is_left_out_with_a_count() {
    let conn = umcode_db(&[("fork", "1", &lineage("r", Some("r"), "fork", ""))]);
    add_threads(&conn, &[("a", "1", &top("a")), ("b", "1", "{}")]);
    conn.execute_batch(UNREADABLE_SUBS).unwrap();
    add_v1(&conn, "old");
    let (found, log) = read(&conn, None);
    assert_eq!(
        ids(&found),
        ["fork"],
        "a fork is no child whatever else names it"
    );
    for skipped in [
        "\"umcode_thread_ambiguous\" query=\"threads_v2\" count=2",
        "\"umcode_thread_ambiguous\" query=\"threads_v1\" count=1",
    ] {
        assert!(log.contains(skipped), "{skipped}: {log}");
    }

    let conn = db(MESSAGES_ONLY);
    conn.execute_batch(UNREADABLE_SUBS).unwrap();
    say(&conn, "a");
    say(&conn, "b");
    let (found, log) = read(&conn, None);
    assert!(found.threads.is_empty());
    let skipped = "\"umcode_thread_ambiguous\" query=\"message_threads_v1\" count=2";
    assert!(log.contains(skipped), "{log}");
}

/// Runs `list` with an empty family index, which still knows a delegated task by its id.
fn without_evidence<T>(conn: &Connection, list: impl FnOnce(&Source<'_>) -> T) -> (T, String) {
    let schema = Schema::load(conn).unwrap();
    logged(|| {
        let cx = Source {
            main: &Reader::new(conn),
            schema: &schema,
            fork: None,
            family: &Family::default(),
        };
        list(&cx)
    })
}

#[test]
fn a_list_passes_a_bounded_number_of_hidden_threads_and_reports_the_rest() {
    for (hidden, listed) in [(MAX_WALKED - 1, true), (MAX_WALKED, false)] {
        let conn = db(&format!(
            "CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {hidden})
               INSERT INTO projection_threads SELECT 'thread:delegated-task:' || i FROM n;
             INSERT INTO projection_threads VALUES ('z');"
        ));
        let (found, log) =
            without_evidence(&conn, |cx| read_candidates(cx, &HashMap::new()).unwrap());
        assert_eq!(found.threads.len(), usize::from(listed));
        assert_eq!(found.left, usize::from(!listed));
        assert_eq!(log.contains("umcode_thread_walk_capped"), !listed, "{log}");
    }
}

#[test]
fn the_message_only_walk_is_bounded_too() {
    let conn = db(MESSAGES_ONLY);
    for id in ["a", "thread:delegated-task:a", "z"] {
        say(&conn, id);
    }
    for (max_walked, expected, more) in [(3, vec!["a", "z"], false), (2, vec!["a"], true)] {
        let ((ids, left), log) = without_evidence(&conn, |cx| {
            let (name, table) = ("message_threads_v1", "projection_thread_messages");
            message_thread_ids(cx, name, table, max_walked).unwrap()
        });
        assert_eq!(ids, expected);
        assert_eq!(left, more);
        assert_eq!(log.contains("umcode_thread_walk_capped"), more, "{log}");
    }
}

#[test]
fn settled_top_level_v2_threads_are_skipped_and_logged() {
    let conn = umcode_db(&[
        ("live", "1", &top("live")),
        (
            "unsettled",
            "1",
            r#"{"settledOverride":"unsettled","settledAt":null}"#,
        ),
        ("blank_at", "1", r#"{"settledAt":"   "}"#),
        ("broken", "1", "not json"),
        ("by_override", "2", r#"{"settledOverride":"settled"}"#),
        ("by_at", "2", r#"{"settledAt":"2026-06-01T00:00:00Z"}"#),
        (
            "by_both",
            "2",
            r#"{"settledOverride":"settled","settledAt":"2026-06-01T00:00:00Z"}"#,
        ),
        ("archived_settled", "2", r#"{"settledOverride":"settled"}"#),
    ]);
    conn.execute_batch(
        "UPDATE orchestration_v2_projection_threads SET archived_at = '9' WHERE thread_id = 'archived_settled';",
    )
    .unwrap();
    let (found, log) = read(&conn, None);
    assert_eq!(ids(&found), ["blank_at", "broken", "live", "unsettled"]);
    assert_eq!(found.left, 0);
    assert!(
        log.contains("reason=\"umcode_settled_threads_skipped\" count=3"),
        "{log}"
    );
}
