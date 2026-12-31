// SPDX-License-Identifier: AGPL-3.0-only

mod commit_reads;
pub(in crate::import) mod logs;
pub(super) mod read_bounds;
mod settings;
mod sqlite;

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use rusqlite::Connection;

use akort_daemon_kernel::test_support::TempDir;

use self::logs::logged;
use super::assemble::{Listing, Source, list};
use super::family::Family;
use super::reader::Reader;
use super::schema::Schema;
use super::threads::{Candidate, read_candidates};
use crate::import::add_t3_lookup_indexes;
use crate::import::snapshots::{T3_DB, scan, scan_and_load_snapshot};
use crate::import::source::SourceKind;
use crate::import::test_support::UMCODE_MAIN_SQL;

pub(in crate::import) fn t3_db(path: &Path, sql: &str) {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(sql).unwrap();
    add_t3_lookup_indexes(&conn).unwrap();
}

/// The real schema with threads given as (id, updated_at, payload).
pub(super) fn umcode_db(threads: &[(&str, &str, &str)]) -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(UMCODE_MAIN_SQL).unwrap();
    add_threads(&conn, threads);
    super::reader::meter(&mut conn).unwrap();
    conn
}

pub(super) fn add_threads(conn: &Connection, threads: &[(&str, &str, &str)]) {
    for (id, updated_at, payload) in threads {
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
               default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
             VALUES (?1, 'p', 'Title ' || ?1, 'claude', 'full', 'default', '1', ?2, ?3)",
            [id, updated_at, payload],
        )
        .unwrap();
    }
}

pub(super) fn add_sub(conn: &Connection, id: &str, parent: &str, child: Option<&str>) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
           provider, child_thread_id, origin, status, started_at, updated_at, payload_json)
         VALUES (?1, ?2, 'n', 'claude', ?3, 'app', 'running', ?1, '9', '{}')",
        rusqlite::params![id, parent, child],
    )
    .unwrap();
}

/// A payload with the lineage Umcode writes; `extra` adds lineage fields.
pub(super) fn lineage(root: &str, parent: Option<&str>, relation: &str, extra: &str) -> String {
    let quoted = |text: Option<&str>| text.map_or("null".to_owned(), |text| format!("\"{text}\""));
    let relation = quoted(Some(relation).filter(|relation| !relation.is_empty()));
    format!(
        "{{\"lineage\":{{\"rootThreadId\":\"{root}\",\"parentThreadId\":{},\"relationshipToParent\":{relation}{extra}}}}}",
        quoted(parent)
    )
}

fn candidates(conn: &Connection) -> Vec<Candidate> {
    let schema = Schema::load(conn).unwrap();
    let main = Reader::new(conn);
    let cx = Source {
        main: &main,
        schema: &schema,
        fork: None,
        family: &Family::read(&main, &schema, None),
    };
    read_candidates(&cx, &HashMap::new()).unwrap().threads
}

fn candidate_ids(conn: &Connection) -> Vec<String> {
    let ids = candidates(conn).into_iter().map(|c| c.thread.thread_id);
    ids.collect()
}

pub(super) fn listing(conn: &Connection) -> Listing {
    let schema = Schema::load(conn).unwrap();
    let main = Reader::new(conn);
    let cx = Source {
        main: &main,
        schema: &schema,
        fork: None,
        family: &Family::read(&main, &schema, None),
    };
    let candidates = read_candidates(&cx, &HashMap::new()).unwrap();
    list(&cx, candidates).unwrap()
}

const T3_BASE: &str = "CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY);
        CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT,
          text TEXT, created_at TEXT);
        CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, thread_id TEXT,
          role TEXT, streaming INTEGER, created_at TEXT, payload_json TEXT);
        CREATE INDEX idx_projection_thread_messages_thread_created_id
          ON projection_thread_messages(thread_id, created_at, message_id);
        CREATE INDEX orchestration_v2_projection_messages_thread_created_idx
          ON orchestration_v2_projection_messages(thread_id, created_at, message_id);";

#[test]
fn t3_preview_and_commit_loader_handle_malformed_and_bounded_turns() {
    let state = TempDir::new("snap-t3-state");
    let source = TempDir::new("snap-t3-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let db = root.join(T3_DB);
    t3_db(
        &db,
        &format!(
            "{T3_BASE}
                INSERT INTO projection_threads VALUES ('big'), ('bad'), ('ok'), ('sys'), ('empty');
                WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 40)
                  INSERT INTO projection_thread_messages SELECT 'b' || i, 'big', 'user', 'q' || i, printf('%06d', i) FROM n;
                INSERT INTO projection_thread_messages VALUES ('s1', 'sys', 'system', 'tool output', '1');
                INSERT INTO projection_thread_messages VALUES ('s2', 'sys', 'user', 'kept', '2');
                INSERT INTO orchestration_v2_projection_messages VALUES
                  ('x1', 'bad', 'user', 0, '1', 'not json'),
                  ('x2', 'ok', 'user', 0, '1', '{{\"text\":\"fine\"}}'),
                  ('x3', 'ok', 'assistant', 1, '2', '{{\"text\":\"still streaming\"}}');"
        ),
    );
    let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
    let plan = scanned.migration.expect("migration plan");
    let ids: Vec<&str> = plan.threads.iter().map(|t| t.thread_id.as_str()).collect();
    assert!(!ids.contains(&"empty"), "0-message threads are skipped");
    assert!(ids.contains(&"big") && ids.contains(&"ok") && ids.contains(&"sys"));

    let (_, loaded) = scan_and_load_snapshot(
        SourceKind::T3Code,
        root.to_str().unwrap(),
        &state.0,
        &[
            "thread:big".into(),
            "thread:ok".into(),
            "thread:sys".into(),
            "thread:bad".into(),
        ],
        10,
    )
    .unwrap();
    assert_eq!(loaded["thread:big"].turns.len(), 11);
    let note = &loaded["thread:big"].turns[10].text;
    assert_eq!(note, "31 earlier messages not imported.");
    assert_eq!(loaded["thread:big"].truncated_earlier, 31);
    assert_eq!(loaded["thread:big"].turns[0].text, "q31");
    assert_eq!(loaded["thread:big"].turns[9].text, "q40");
    assert_eq!(loaded["thread:ok"].turns.len(), 1);
    assert_eq!(loaded["thread:ok"].turns[0].text, "fine");
    assert_eq!(loaded["thread:sys"].turns.len(), 1);
    assert_eq!(loaded["thread:sys"].turns[0].text, "kept");
    let bad = &loaded["thread:bad"].turns;
    assert_eq!((bad.len(), bad[0].role.as_str()), (1, "system"));
    assert_eq!(bad[0].text, "1 message could not be read, so not imported.");
}

#[test]
fn t3_subagents_archived_and_deleted_threads_are_excluded() {
    let state = TempDir::new("snap-sub-state");
    let source = TempDir::new("snap-sub-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let db = root.join(T3_DB);
    t3_db(
        &db,
        "CREATE TABLE projection_projects (
                project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT,
                default_model_selection_json TEXT, deleted_at TEXT, archived_at TEXT
             );
             CREATE TABLE orchestration_v2_projection_threads (
                thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, default_provider TEXT,
                active_provider_thread_id TEXT, created_at TEXT, updated_at TEXT,
                archived_at TEXT, deleted_at TEXT, payload_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_subagents (
                subagent_id TEXT PRIMARY KEY, thread_id TEXT, child_thread_id TEXT
             );
             CREATE TABLE orchestration_v2_projection_provider_threads (
                provider_thread_id TEXT PRIMARY KEY, thread_id TEXT, provider TEXT,
                driver TEXT, provider_instance_id TEXT, payload_json TEXT
             );
             CREATE TABLE orchestration_v2_projection_messages (
                message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT,
                streaming INTEGER, created_at TEXT, payload_json TEXT
             );
             INSERT INTO projection_projects VALUES
               ('p-active', 'Akort', '/projects/akort', '{\"model\":\"claude-opus-4-6\"}', NULL, NULL),
               ('p-deleted', 'Old', '/projects/old', NULL, '2026-01-01', NULL),
               ('p-arch', 'Arch', '/projects/arch', NULL, NULL, '2026-01-02');
             INSERT INTO orchestration_v2_projection_threads VALUES
               ('t-top', 'p-active', 'Top Thread', 'claudeAgent', 'pt-1', '2026-01-01', '2026-01-05', NULL, NULL, '{\"lineage\":{}}'),
               ('t-sub-lineage', 'p-active', 'Child 1', 'claudeAgent', NULL, '2026-01-01', '2026-01-06', NULL, NULL, '{\"lineage\":{\"parentThreadId\":\"t-top\"}}'),
               ('t-sub-table', 'p-active', 'Child 2', 'claudeAgent', NULL, '2026-01-01', '2026-01-07', NULL, NULL, NULL),
               ('t-arch', 'p-active', 'Archived', 'claudeAgent', NULL, '2026-01-01', '2026-01-08', '2026-01-09', NULL, '{}'),
               ('t-del', 'p-active', 'Deleted', 'claudeAgent', NULL, '2026-01-01', '2026-01-08', NULL, '2026-01-09', '{}');
             INSERT INTO orchestration_v2_projection_subagents VALUES ('sub-1', 't-top', 't-sub-table');
             INSERT INTO orchestration_v2_projection_provider_threads VALUES
               ('pt-1', 't-top', 'claudeAgent', 'claude', 'inst-1', '{\"nativeThreadRef\":{\"nativeId\":\"sess-abc\"}}');
             INSERT INTO orchestration_v2_projection_messages VALUES
               ('m1', 't-top', 'user', 0, '2026-01-01', '{\"text\":\"hello top\"}'),
               ('m2', 't-sub-lineage', 'user', 0, '2026-01-01', '{\"text\":\"child 1\"}'),
               ('m3', 't-sub-table', 'user', 0, '2026-01-01', '{\"text\":\"child 2\"}'),
               ('m4', 't-arch', 'user', 0, '2026-01-01', '{\"text\":\"arch\"}'),
               ('m5', 't-del', 'user', 0, '2026-01-01', '{\"text\":\"del\"}');",
    );
    let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
    let plan = scanned.migration.expect("plan");
    assert_eq!(plan.projects.len(), 1);
    assert_eq!(plan.projects[0].project_key, "p-active");
    assert_eq!(
        plan.projects[0].default_model.as_deref(),
        Some("claude-opus-4-6")
    );
    assert_eq!(plan.threads.len(), 1);
    let thread = &plan.threads[0];
    assert_eq!(thread.thread_id, "t-top");
    assert_eq!(thread.source_path, "thread:t-top");
    assert_eq!(thread.provider.as_deref(), Some("claude"));
    assert_eq!(thread.native_session_id.as_deref(), Some("sess-abc"));
    assert_eq!(thread.message_count, 1);
}

#[test]
fn t3_preview_skips_threads_with_only_system_or_streaming_messages() {
    let state = TempDir::new("snap-sys-only-state");
    let source = TempDir::new("snap-sys-only-src");
    let root = fs::canonicalize(&source.0).unwrap();
    t3_db(
        &root.join(T3_DB),
        &format!(
            "{T3_BASE}
                 INSERT INTO projection_threads VALUES ('only-sys'), ('only-stream'), ('real');
                 INSERT INTO projection_thread_messages VALUES ('m1', 'only-sys', 'system', 'sys only', '1');
                 INSERT INTO orchestration_v2_projection_messages VALUES
                   ('m2', 'only-stream', 'assistant', 1, '1', '{{\"text\":\"in flight\"}}'),
                   ('m3', 'real', 'user', 0, '1', '{{\"text\":\"visible\"}}');"
        ),
    );
    let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
    let ids: Vec<String> = scanned
        .migration
        .unwrap()
        .threads
        .into_iter()
        .map(|t| t.thread_id)
        .collect();
    assert_eq!(ids, vec!["real"]);
}

#[test]
fn forks_and_empty_roots_are_candidates_and_workflow_steps_come_last() {
    let conn = umcode_db(&[
        ("root", "1", &lineage("root", None, "", "")),
        ("fork", "2", &lineage("root", Some("root"), "fork", "")),
        (
            "side",
            "3",
            &lineage("root", Some("root"), "fork", ",\"sideChat\":true"),
        ),
        ("sub", "4", &lineage("root", Some("root"), "subagent", "")),
        (
            "step",
            "5",
            &lineage("step", None, "", ",\"workflowStep\":true"),
        ),
        (
            "model",
            "0",
            r#"{"modelSelection":{"instanceId":" ","provider":"codex","model":5},"model":"gpt"}"#,
        ),
    ]);
    let (found, log) = logged(|| candidates(&conn));
    let rows: Vec<_> = found
        .iter()
        .map(|c| {
            let t = &c.thread;
            (t.thread_id.as_str(), t.outline.fork, t.message_count)
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("fork", true, 0),
            ("root", false, 0),
            ("model", false, 0),
            ("step", false, 0),
        ]
    );
    assert_eq!(found[2].thread.provider.as_deref(), Some("codex"));
    assert_eq!(found[2].thread.model.as_deref(), Some("gpt"));
    assert!(!log.contains("umcode_"), "{log}");

    let schema = Schema::load(&conn).unwrap();
    let family = Family::read(&Reader::new(&conn), &schema, None);
    let owners = ["root", "fork", "step", "sub", "side"].map(|id| family.owner_of(id));
    assert_eq!(owners, [None, None, None, Some("root"), Some("root")]);

    let listed = listing(&conn).threads;
    let ids: Vec<&str> = listed.iter().map(|t| t.thread_id.as_str()).collect();
    assert_eq!(
        ids,
        ["fork", "root"],
        "a fork always, an empty root for its agent"
    );
}

#[test]
fn only_a_fork_stays_listed_when_a_subagent_row_names_it() {
    let named = [
        ("top", lineage("top", None, "", ""), false),
        ("fork", lineage("r", Some("r"), "fork", ""), true),
        ("sub", lineage("r", Some("r"), "subagent", ""), false),
        ("parentless", lineage("r", None, "subagent", ""), false),
        ("foreign", lineage("r", None, "", ""), false),
        ("odd", lineage("odd", None, "cousin", ""), false),
        ("rootless", r#"{"lineage":{}}"#.to_owned(), false),
        ("missing", "{}".to_owned(), false),
        ("broken", "not json".to_owned(), false),
    ];
    for (id, payload, stays) in named {
        let conn = umcode_db(&[(id, "1", &payload)]);
        let by_lineage = !matches!(id, "sub" | "parentless" | "foreign" | "odd");
        assert_eq!(!candidate_ids(&conn).is_empty(), by_lineage, "{id} unnamed");
        add_sub(&conn, "s", "r", Some(id));
        assert_eq!(!candidate_ids(&conn).is_empty(), stays, "{id} named");
    }
}

#[test]
fn a_v1_row_never_brings_back_a_thread_v2_archived_deleted_or_nested() {
    let conn = umcode_db(&[
        ("archived", "1", &lineage("archived", None, "", "")),
        ("deleted", "1", &lineage("deleted", None, "", "")),
        ("nested", "1", &lineage("r", Some("r"), "subagent", "")),
        ("both", "1", &lineage("both", None, "", "")),
    ]);
    conn.execute_batch(
        "UPDATE orchestration_v2_projection_threads SET archived_at = '2' WHERE thread_id = 'archived';
         UPDATE orchestration_v2_projection_threads SET deleted_at = '2' WHERE thread_id = 'deleted';
         INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at)
           VALUES ('archived', 'p', 'A', '1', '1'), ('deleted', 'p', 'D', '1', '1'),
             ('nested', 'p', 'N', '1', '1'), ('both', 'p', 'B', '1', '1'), ('old', 'p', 'O', '1', '1');",
    )
    .unwrap();
    assert_eq!(candidate_ids(&conn), ["both", "old"]);
}

#[test]
fn every_cut_thread_list_warns_with_its_counts() {
    let conn = umcode_db(&[]);
    conn.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1001)
           INSERT INTO orchestration_v2_projection_threads (thread_id, project_id, title,
             default_provider, runtime_mode, interaction_mode, created_at, updated_at, payload_json)
           SELECT printf('t%04d', i), 'p', 'T', 'claude', 'full', 'default', '1', '1', '{}' FROM n;
         INSERT INTO projection_thread_messages (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
           SELECT 'm' || thread_id, thread_id, 'user', 'q', 0, '1', '1' FROM orchestration_v2_projection_threads;
         INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at)
           VALUES ('v1', 'p', 'V1', '1', '1');",
    )
    .unwrap();
    let (listing, log) = logged(|| listing(&conn));
    assert_eq!((listing.threads.len(), listing.left), (250, 752));
    for cut in [
        "query=\"threads_v2\" found_at_least=1001 kept=1000",
        "query=\"threads_v1\" found_at_least=1 kept=0",
        "query=\"threads\" found_at_least=1000 kept=250",
    ] {
        assert!(log.contains(cut), "{cut}: {log}");
    }
}

#[test]
fn the_message_only_walk_warns_only_when_threads_are_left() {
    for (threads, warns) in [(1_000, false), (1_001, true)] {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT);
             CREATE INDEX by_thread ON projection_thread_messages(thread_id);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {threads})
               INSERT INTO projection_thread_messages SELECT 'm' || i, printf('t%04d', i), 'user' FROM n;"
        ))
        .unwrap();
        let (ids, log) = logged(|| candidate_ids(&conn));
        assert_eq!(ids.len(), 1_000);
        let warned = log.contains("umcode_threads_capped")
            && log.contains("query=\"message_threads_v1\" found_at_least=1001 kept=1000");
        assert_eq!(warned, warns, "{log}");
    }
}
