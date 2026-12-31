// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;

use akort_daemon_kernel::test_support::TempDir;
use rusqlite::Connection;

use super::*;
use crate::import::snapshots::{T3_DB, scan, scan_and_load_snapshot};
use crate::import::source::SourceKind;
use crate::import::t3::family::Family;
use crate::import::t3::tests::logs::logged;
use crate::import::t3::tests::{add_threads, lineage, umcode_db};
use crate::import::test_support::UMCODE_MAIN_SQL;

const CLAUDE: ProviderFamily = ProviderFamily::Claude;
const CODEX: ProviderFamily = ProviderFamily::Codex;
const OTHER: ProviderFamily = ProviderFamily::Other;

fn within(conn: &Connection, caps: Caps) -> Vec<OwnedSession> {
    let schema = Schema::load(conn).unwrap();
    let main = Reader::new(conn);
    let family = Family::default();
    let cx = Source {
        main: &main,
        schema: &schema,
        fork: None,
        family: &family,
    };
    collect(&cx, caps)
}

fn owned(conn: &Connection) -> Vec<OwnedSession> {
    within(conn, Caps::DEFAULT)
}

fn ids(sessions: &[OwnedSession]) -> Vec<&str> {
    let ids = sessions.iter().map(|session| session.native_id.as_str());
    ids.collect()
}

fn session(id: &str, families: &[ProviderFamily], is_unknown: bool) -> OwnedSession {
    OwnedSession {
        native_id: id.to_owned(),
        families: families.iter().copied().collect(),
        is_unknown,
    }
}

/// `driver` and `provider` are SQL values.
fn provider_thread(conn: &Connection, id: &str, driver: &str, provider: &str, payload: &str) {
    conn.execute(
        &format!(
            "INSERT INTO orchestration_v2_projection_provider_threads
               (provider_thread_id, thread_id, provider, driver, status, updated_at, payload_json)
             VALUES (?1, 'gone', {provider}, {driver}, 'idle', '1', ?2)"
        ),
        [id, payload],
    )
    .unwrap();
}

fn native(id: &str) -> String {
    format!(r#"{{"nativeThreadRef":{{"nativeId":"{id}"}}}}"#)
}

fn provider_session(conn: &Connection, id: &str, driver: &str, payload: &str) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_provider_sessions
           (provider_session_id, provider, driver, status, updated_at, payload_json)
         VALUES (?1, 'my instance', ?2, 'idle', '1', ?3)",
        [id, driver, payload],
    )
    .unwrap();
}

fn binding(conn: &Connection, session: &str, thread: &str) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_provider_session_bindings VALUES (?1, ?2)",
        [session, thread],
    )
    .unwrap();
}

fn thread_session(conn: &Connection, thread: &str, provider: &str, session: &str, native: &str) {
    conn.execute(
        "INSERT INTO projection_thread_sessions
           (thread_id, status, provider_name, provider_session_id, provider_thread_id, updated_at)
         VALUES (?1, 'idle', ?2, ?3, ?4, '1')",
        [thread, provider, session, native],
    )
    .unwrap();
}

fn runtime(conn: &Connection, thread: &str, provider: &str, cursor: &str) {
    conn.execute(
        "INSERT INTO provider_session_runtime
           (thread_id, provider_name, adapter_key, status, last_seen_at, resume_cursor_json)
         VALUES (?1, ?2, ?2, 'stopped', '1', ?3)",
        [thread, provider, cursor],
    )
    .unwrap();
}

#[test]
fn every_table_and_id_field_is_read_without_a_thread_row() {
    let conn = umcode_db(&[]);
    let payload = r#"{"nativeThreadRef":{"nativeId":"a1"},"nativeSessionId":"a2"}"#;
    provider_thread(&conn, "pt", "'claudeAgent'", "'x'", payload);
    let payload = r#"{"nativeSessionId":"b1","resume":"b2"}"#;
    provider_session(&conn, "ps", "codex", payload);
    binding(&conn, "c1", "t");
    thread_session(&conn, "t", "codex", "d1", "d2");
    let cursor = r#"{"resume":"e1","sessionId":"e2","threadId":"e3"}"#;
    runtime(&conn, "t", "claudeAgent", cursor);
    let (found, log) = logged(|| owned(&conn));
    assert_eq!(
        found,
        [
            session("a1", &[CLAUDE], false),
            session("a2", &[CLAUDE], false),
            session("b1", &[CODEX], false),
            session("b2", &[CODEX], false),
            session("c1", &[], true),
            session("d1", &[CODEX], false),
            session("d2", &[CODEX], false),
            session("e1", &[CLAUDE], false),
            session("e2", &[CLAUDE], false),
            session("e3", &[CLAUDE], false),
        ]
    );
    assert_eq!(log, "");
}

#[test]
fn sessions_of_archived_deleted_child_and_surplus_threads_count() {
    let conn = umcode_db(&[]);
    let root = lineage("t0", None, "", "");
    let child = lineage("t0", Some("t0"), "subagent", "");
    for at in 0..1_100 {
        let id = format!("t{at}");
        let payload = if at < 300 { &root } else { &child };
        add_threads(&conn, &[(&id, "1", payload)]);
        provider_thread(
            &conn,
            &format!("p{at}"),
            "'codex'",
            "'codex'",
            &native(&format!("n{at:04}")),
        );
    }
    conn.execute_batch(
        "UPDATE orchestration_v2_projection_provider_threads SET thread_id = 't' || substr(provider_thread_id, 2);
         UPDATE orchestration_v2_projection_threads SET archived_at = '2' WHERE thread_id = 't1';
         UPDATE orchestration_v2_projection_threads SET deleted_at = '2' WHERE thread_id = 't2';",
    )
    .unwrap();
    let expected: Vec<String> = (0..1_100).map(|at| format!("n{at:04}")).collect();
    assert_eq!(ids(&owned(&conn)), expected);
}

#[test]
fn the_most_reliable_provider_name_decides() {
    let conn = umcode_db(&[]);
    for (id, driver, provider, payload_driver) in [
        ("a", "'claudeAgent'", "'codex'", None),
        ("b", "NULL", "'my work'", Some("codex")),
        ("c", "NULL", "'claudeAgent'", None),
        ("d", "NULL", "'claude-work'", None),
        ("e", "'opencode'", "'x'", None),
        ("f", "'acpRegistry'", "'codex'", None),
        ("g", "' '", "'codex'", None),
    ] {
        let driver_field =
            payload_driver.map_or(String::new(), |name| format!(r#","driver":"{name}""#));
        let payload = format!(r#"{{"nativeSessionId":"{id}"{driver_field}}}"#);
        provider_thread(&conn, id, driver, provider, &payload);
    }
    assert_eq!(
        owned(&conn),
        [
            session("a", &[CLAUDE], false),
            session("b", &[CODEX], false),
            session("c", &[CLAUDE], false),
            session("d", &[], true),
            session("e", &[OTHER], false),
            session("f", &[], true),
            session("g", &[CODEX], false),
        ]
    );
}

#[test]
fn evidence_of_one_id_is_merged() {
    let conn = umcode_db(&[]);
    provider_thread(&conn, "1", "'claudeAgent'", "'x'", &native("n"));
    provider_thread(&conn, "2", "'codex'", "'x'", &native("n"));
    binding(&conn, "n", "t");
    assert_eq!(owned(&conn), [session("n", &[CLAUDE, CODEX], true)]);
}

#[test]
fn ids_umcode_made_are_no_native_ids() {
    let conn = umcode_db(&[]);
    binding(
        &conn,
        "provider-session:provider-instance:codex:shared",
        "t",
    );
    let made = native("provider-thread:provider:codex:native-thread:x");
    provider_thread(&conn, "1", "'codex'", "'codex'", &made);
    thread_session(&conn, "t", "codex", "thread:project:x", "provider-turn:x");
    runtime(
        &conn,
        "t",
        "claudeAgent",
        r#"{"threadId":"t","resume":"n1"}"#,
    );
    let imported = r#"{"threadId":"import:claudeAgent:n2","resume":"n2"}"#;
    runtime(&conn, "import:claudeAgent:n2", "claudeAgent", imported);
    runtime(&conn, "import:codex:n3", "codex", r#"{"threadId":"n3"}"#);
    assert_eq!(ids(&owned(&conn)), ["n1", "n2", "n3"]);
}

#[test]
fn blank_long_and_broken_values_do_not_end_the_read() {
    let conn = umcode_db(&[]);
    let longest = "x".repeat(MAX_ID_BYTES);
    provider_thread(&conn, "1", "'codex'", "'codex'", &native("  "));
    provider_thread(
        &conn,
        "2",
        "'codex'",
        "'codex'",
        &native(&format!("{longest}y")),
    );
    provider_thread(&conn, "3", "'codex'", "'codex'", "not json");
    provider_thread(&conn, "4", "'codex'", "'codex'", r#"{"nativeSessionId":7}"#);
    provider_thread(&conn, "5", "'codex'", "'codex'", &native(&longest));
    provider_thread(&conn, "6", "'codex'", "'codex'", &native(" n "));
    conn.execute_batch(
        "INSERT INTO projection_thread_sessions (thread_id, status, provider_name, provider_session_id, updated_at)
           VALUES ('a', 'idle', 'codex', CAST(x'ff' AS TEXT), '1'), ('b', 'idle', 'codex', 'later', '1');",
    )
    .unwrap();
    let (found, log) = logged(|| owned(&conn));
    assert_eq!(ids(&found), ["later", "n", longest.as_str()]);
    assert!(log.contains("umcode_id_too_long"), "{log}");
    assert!(log.contains("umcode_id_not_text"), "{log}");
}

#[test]
fn pages_pass_rows_whose_key_cannot_be_used() {
    let conn = umcode_db(&[]);
    let long = "k".repeat(MAX_ID_BYTES + 1);
    for (at, key) in [
        "a",
        format!("{long}1").as_str(),
        format!("{long}2").as_str(),
        format!("{long}3").as_str(),
        "z",
    ]
    .into_iter()
    .enumerate()
    {
        provider_thread(&conn, key, "'codex'", "'codex'", &native(&format!("n{at}")));
    }
    for at in 0..5 {
        binding(&conn, "same", &format!("t{at}"));
    }
    binding(&conn, "zlast", "t");
    for page in 1..=6 {
        let found = within(&conn, Caps { rows: 100, page });
        let expected = ["n0", "n1", "n2", "n3", "n4", "same", "zlast"];
        assert_eq!(ids(&found), expected, "pages of {page}");
    }
}

#[test]
fn a_cap_warns_only_when_rows_are_left() {
    let conn = umcode_db(&[]);
    for at in 0..4 {
        provider_thread(
            &conn,
            &format!("{at}"),
            "'codex'",
            "'codex'",
            &native(&format!("n{at}")),
        );
    }
    binding(&conn, "other table", "t");
    let (found, log) = logged(|| within(&conn, Caps { rows: 4, page: 3 }));
    assert_eq!(found.len(), 5);
    assert_eq!(log, "");
    let (found, log) = logged(|| within(&conn, Caps { rows: 3, page: 3 }));
    assert_eq!(ids(&found), ["n0", "n1", "n2", "other table"]);
    assert!(log.contains("umcode_owned_sessions_capped"), "{log}");
}

#[test]
fn a_missing_or_unindexed_table_leaves_the_others() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY);
         CREATE TABLE projection_thread_sessions (thread_id TEXT, provider_session_id TEXT);
         INSERT INTO projection_thread_sessions VALUES ('t', 'unindexed');
         CREATE TABLE orchestration_v2_projection_provider_threads (payload_json TEXT);
         CREATE TABLE provider_session_runtime (thread_id TEXT PRIMARY KEY, resume_cursor_json TEXT);
         INSERT INTO provider_session_runtime VALUES ('t', '{\"resume\":\"n\"}');",
    )
    .unwrap();
    let (found, log) = logged(|| owned(&conn));
    assert_eq!(found, [session("n", &[], true)]);
    assert!(log.contains("umcode_query_refused"), "{log}");
    assert!(log.contains("umcode_owned_sessions_unreadable"), "{log}");
}

#[test]
fn an_unknown_provider_owns_only_without_a_known_one() {
    let owners = |families: &[ProviderFamily], is_unknown| {
        let session = session("n", families, is_unknown);
        [
            SourceKind::ClaudeCode,
            SourceKind::Codex,
            SourceKind::T3Code,
        ]
        .map(|kind| session.owns(kind))
    };
    assert_eq!(owners(&[], true), [true, true, false]);
    assert_eq!(owners(&[], false), [false, false, false]);
    assert_eq!(owners(&[CLAUDE], true), [true, false, false]);
    assert_eq!(owners(&[CODEX], false), [false, true, false]);
    assert_eq!(owners(&[OTHER], true), [false, false, false]);
    assert_eq!(owners(&[CLAUDE, CODEX], false), [true, true, false]);
}

#[test]
fn preview_and_commit_scans_carry_the_sessions_outside_the_digest() {
    let state = TempDir::new("owned-state");
    let source = TempDir::new("owned-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let conn = Connection::open(root.join(T3_DB)).unwrap();
    conn.execute_batch(UMCODE_MAIN_SQL).unwrap();
    add_threads(&conn, &[("t", "1", &lineage("t", None, "", ""))]);
    conn.execute_batch(
        "INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
         VALUES ('m', 't', 'user', 0, '1', '1', '{\"text\":\"Hello\"}');",
    )
    .unwrap();
    let path = root.to_str().unwrap();
    let before = scan(SourceKind::T3Code, path, &state.0).unwrap();
    assert_eq!(before.migration.unwrap().owned_sessions, []);

    provider_thread(&conn, "1", "'codex'", "'codex'", &native("n"));
    let preview = scan(SourceKind::T3Code, path, &state.0).unwrap();
    let selected = ["thread:t".to_owned()];
    let (commit, _) =
        scan_and_load_snapshot(SourceKind::T3Code, path, &state.0, &selected, 10).unwrap();
    for after in [preview, commit] {
        assert_eq!(after.fingerprint.digest, before.fingerprint.digest);
        let sessions = after.migration.unwrap().owned_sessions;
        assert_eq!(sessions, [session("n", &[CODEX], false)]);
    }
}
