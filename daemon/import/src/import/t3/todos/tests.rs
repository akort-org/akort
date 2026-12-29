// SPDX-License-Identifier: AGPL-3.0-only

mod bounds;

use rusqlite::{Connection, params};
use serde_json::json;

use super::super::tests::logs::logged;
use super::*;
use crate::import::test_support::{UMCODE_FORK_SQL, UMCODE_MAIN_SQL};

const SECRET: &str = "ghp_abcdefghijklmnop1234";

fn db(sql: &str) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(sql).unwrap();
    conn
}

struct Row<'a> {
    id: &'a str,
    title: &'a str,
    status: &'a str,
    front: Option<&'a str>,
    why: Option<&'a str>,
    unpark: Option<&'a str>,
    close: Option<&'a str>,
}

const PLAIN: Row<'static> = Row {
    id: "a",
    title: "Title",
    status: "pending",
    front: None,
    why: None,
    unpark: None,
    close: None,
};

fn add(fork: &Connection, sort_key: i64, row: &Row<'_>) {
    let closed = matches!(row.status, "done" | "dropped").then_some("9");
    fork.execute_batch("PRAGMA ignore_check_constraints = ON")
        .unwrap();
    fork.execute(
        "INSERT INTO fork_orch_todos (thread_id, id, title, status, front_state, why, unpark_condition,
           origin_thread_id, sort_key, revision, created_at, updated_at, closed_at, closed_by, close_reason)
         VALUES ('t', ?1, ?2, ?3, ?4, ?5, ?6, 't', ?7, 1, '1', '1', ?8, ?9, ?10)",
        params![
            row.id,
            row.title,
            row.status,
            row.front,
            row.why,
            row.unpark,
            sort_key,
            closed,
            closed.map(|_| "system"),
            row.close
        ],
    )
    .unwrap();
}

fn add_run(main: &Connection, id: &str, ordinal: i64) {
    main.execute(
        "INSERT INTO orchestration_v2_projection_runs
           (run_id, thread_id, ordinal, provider, status, requested_at, payload_json)
         VALUES (?1, 't', ?2, 'claude', 'completed', '1', '{}')",
        params![id, ordinal],
    )
    .unwrap();
}

fn add_plan(
    main: &Connection,
    id: &str,
    run: Option<&str>,
    kind: &str,
    status: &str,
    payload: &str,
) {
    main.execute(
        "INSERT INTO orchestration_v2_projection_plans
           (plan_id, thread_id, run_id, node_id, kind, status, payload_json)
         VALUES (?1, 't', ?2, 'n', ?3, ?4, ?5)",
        params![id, run, kind, status, payload],
    )
    .unwrap();
}

fn steps(texts: &[(&str, &str)]) -> String {
    let steps: Vec<_> = texts
        .iter()
        .map(|(text, status)| json!({"id": text, "text": text, "status": status}))
        .collect();
    json!({ "steps": steps }).to_string()
}

fn read_all(fork: Option<&Connection>, main: &Connection) -> (ReadTodos, String) {
    let (read, log) = logged(|| {
        let main = Reader::new(main);
        let fork = fork.map(|fork| Reader::beside(fork, &main));
        read_todos(fork.as_ref(), Some(&main), "t", AgentSlot::Child(3))
    });
    (read.unwrap(), log)
}

fn read(fork: Option<&Connection>, main: &Connection) -> (Vec<LoadedTodo>, String) {
    let (read, log) = read_all(fork, main);
    assert_eq!(read.unread, 0);
    (read.todos, log)
}

fn titles(todos: &[LoadedTodo]) -> Vec<&str> {
    todos.iter().map(|todo| todo.title.as_str()).collect()
}

#[test]
fn each_fork_status_maps_as_specified_and_tombstones_are_skipped() {
    let (fork, main) = (db(UMCODE_FORK_SQL), db(UMCODE_MAIN_SQL));
    add_plan(
        &main,
        "p",
        None,
        "todo_list",
        "active",
        &steps(&[("native", "pending")]),
    );
    let front = |front| Row {
        front: Some(front),
        why: Some("waits"),
        unpark: Some("answer"),
        ..PLAIN
    };
    let status = |status| Row { status, ..PLAIN };
    let dropped = |close| Row {
        close: Some(close),
        ..status("dropped")
    };
    let rows = [
        status("pending"),
        status("in_progress"),
        front("parked"),
        Row {
            status: "in_progress",
            ..front("needs_owner")
        },
        status("done"),
        dropped("obsolete"),
        dropped("handed_up"),
    ];
    for (index, row) in rows.iter().enumerate() {
        let id = format!("r{index}");
        add(
            &fork,
            10 - index as i64,
            &Row {
                id: &id,
                title: &id,
                ..*row
            },
        );
    }
    let (todos, log) = read(Some(&fork), &main);
    let got: Vec<_> = todos
        .iter()
        .map(|t| {
            (
                t.title.as_str(),
                t.state,
                t.reason.as_deref(),
                t.unblock_when.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("r5", TodoState::Cancelled, Some("obsolete"), None),
            ("r4", TodoState::Done, None, None),
            (
                "r3",
                TodoState::Blocked,
                Some("Needs owner: waits"),
                Some("answer")
            ),
            ("r2", TodoState::Blocked, Some("waits"), Some("answer")),
            ("r1", TodoState::InProgress, None, None),
            ("r0", TodoState::Pending, None, None),
        ]
    );
    assert!(todos.iter().all(|todo| todo.agent == AgentSlot::Child(3)));
    assert_eq!(log, "");
}

#[test]
fn the_native_list_is_used_only_without_a_live_fork_row() {
    let main = db(UMCODE_MAIN_SQL);
    let native = steps(&[
        ("one", "pending"),
        ("two", "running"),
        ("three", "completed"),
    ]);
    add_plan(&main, "p", None, "todo_list", "active", &native);

    let (todos, _) = read(None, &main);
    assert_eq!(titles(&todos), ["one", "two", "three"]);
    let states: Vec<_> = todos.iter().map(|todo| todo.state).collect();
    assert_eq!(
        states,
        [TodoState::Pending, TodoState::InProgress, TodoState::Done]
    );

    let fork = db(UMCODE_FORK_SQL);
    let dropped = Row {
        id: "d",
        title: "gone",
        status: "dropped",
        ..PLAIN
    };
    add(&fork, 1, &dropped);
    add(
        &fork,
        2,
        &Row {
            id: "e",
            close: Some("handed_up"),
            ..dropped
        },
    );
    assert_eq!(
        titles(&read(Some(&fork), &main).0),
        ["gone", "one", "two", "three"]
    );

    add(
        &fork,
        3,
        &Row {
            status: "done",
            ..PLAIN
        },
    );
    assert_eq!(titles(&read(Some(&fork), &main).0), ["gone", "Title"]);
}

#[test]
fn the_latest_run_wins_and_the_list_without_a_run_is_the_fallback() {
    let main = db(UMCODE_MAIN_SQL);
    let list = |name: &str| steps(&[(name, "pending")]);
    add_run(&main, "r1", 1);
    add_run(&main, "r2", 2);
    add_run(&main, "r3", 3);
    add_plan(&main, "z-free", None, "todo_list", "active", &list("free"));
    add_plan(
        &main,
        "y-gone",
        Some("missing"),
        "todo_list",
        "active",
        &list("gone"),
    );
    assert_eq!(titles(&read(None, &main).0), ["free"]);
    add_plan(
        &main,
        "x-old",
        Some("r1"),
        "todo_list",
        "active",
        &list("old"),
    );
    add_plan(
        &main,
        "a",
        Some("r2"),
        "todo_list",
        "completed",
        &list("first"),
    );
    add_plan(
        &main,
        "b",
        Some("r2"),
        "todo_list",
        "active",
        &list("second"),
    );
    add_plan(
        &main,
        "c",
        Some("r3"),
        "todo_list",
        "superseded",
        &list("superseded"),
    );
    assert_eq!(titles(&read(None, &main).0), ["second"]);
}

#[test]
fn malformed_native_lists_and_unknown_values_are_warned_about_and_skipped() {
    for payload in ["{", "[]", "{\"steps\":7}"] {
        let main = db(UMCODE_MAIN_SQL);
        add_plan(&main, "p", None, "todo_list", "active", payload);
        let (read, log) = read_all(None, &main);
        assert!(read.todos.is_empty() && read.unreadable, "{payload}");
        assert!(log.contains("umcode_json_unreadable"), "{payload}: {log}");
    }
    let main = db(UMCODE_MAIN_SQL);
    let mixed = "{\"steps\":[7,{\"text\":\"x\"},{\"text\":\"y\",\"status\":\"odd\"},{\"text\":\"ok\",\"status\":\"pending\"}]}";
    add_plan(&main, "p", None, "todo_list", "active", mixed);
    let (todos, log) = read(None, &main);
    assert_eq!(titles(&todos), ["ok"]);
    assert!(
        log.contains("umcode_todo_invalid") && log.contains("count=3"),
        "{log}"
    );

    let fork = db(UMCODE_FORK_SQL);
    add(
        &fork,
        1,
        &Row {
            status: "odd",
            ..PLAIN
        },
    );
    add(
        &fork,
        2,
        &Row {
            id: "b",
            title: " ",
            ..PLAIN
        },
    );
    fork.execute_batch("UPDATE fork_orch_todos SET why = CAST(x'ff' AS TEXT) WHERE id = 'b'")
        .unwrap();
    let (todos, log) = read(Some(&fork), &main);
    assert_eq!(titles(&todos), [UNTITLED]);
    assert!(
        log.contains("umcode_todo_invalid") && log.contains("count=1"),
        "{log}"
    );
}

#[test]
fn an_oversized_native_list_is_reported_and_not_replaced_by_an_older_one() {
    let main = db(UMCODE_MAIN_SQL);
    add_run(&main, "r1", 1);
    add_run(&main, "r2", 2);
    add_plan(
        &main,
        "a",
        Some("r1"),
        "todo_list",
        "active",
        &steps(&[("old", "pending")]),
    );
    let huge = steps(&[(&"x".repeat(MAX_PAYLOAD_BYTES), "pending")]);
    add_plan(&main, "b", Some("r2"), "todo_list", "active", &huge);
    let (read, log) = read_all(None, &main);
    assert!(read.todos.is_empty() && read.unreadable);
    assert!(log.contains("umcode_json_unreadable"), "{log}");
}

#[test]
fn text_is_scrubbed_and_clipped_and_a_cut_credential_does_not_leak() {
    let (fork, main) = (db(UMCODE_FORK_SQL), db(UMCODE_MAIN_SQL));
    let title = format!("{SECRET} {}", "é".repeat(200));
    let lead = "w ".repeat((NOTE_READ_BYTES - 24) / 2);
    let why = format!("{lead}https://user:hunter2hunter2@example.com/x");
    let unpark = format!("use {SECRET}");
    add(
        &fork,
        1,
        &Row {
            title: &title,
            front: Some("parked"),
            why: Some(&why),
            unpark: Some(&unpark),
            ..PLAIN
        },
    );
    let (todos, _) = read(Some(&fork), &main);
    assert!(todos[0].title.len() <= MAX_TODO_TITLE_BYTES);
    assert!(todos[0].reason.as_ref().unwrap().len() <= MAX_NOTE_BYTES);
    let all = format!("{todos:?}");
    assert!(!all.contains("ghp_") && !all.contains("hunter2"), "{all}");
}

#[test]
fn a_cut_keeps_open_todos_and_counts_the_rest() {
    let (fork, main) = (db(UMCODE_FORK_SQL), db(UMCODE_MAIN_SQL));
    for index in 0..MAX_TODOS as i64 + 5 {
        let id = format!("d{index}");
        add(
            &fork,
            index,
            &Row {
                id: &id,
                status: "dropped",
                ..PLAIN
            },
        );
    }
    add(
        &fork,
        9_999,
        &Row {
            id: "open",
            title: "open",
            ..PLAIN
        },
    );
    let ReadTodos { todos, unread, .. } = read_all(Some(&fork), &main).0;
    assert_eq!(todos.len(), MAX_TODOS);
    assert_eq!(todos.last().unwrap().title, "open");
    assert_eq!(unread, 6);

    let done = vec![("done", "completed"); MAX_TODOS];
    let mut list = vec![("open", "pending")];
    list.extend(done);
    list.push(("last", "running"));
    add_plan(&main, "p", None, "todo_list", "active", &steps(&list));
    let ReadTodos { todos, unread, .. } = read_all(None, &main).0;
    assert_eq!(todos.len(), MAX_TODOS);
    assert_eq!(
        (todos[0].title.as_str(), todos[999].title.as_str()),
        ("open", "last")
    );
    assert_eq!(unread, 2);
}

#[test]
fn only_a_draft_or_active_proposed_plan_is_read_and_its_cut_is_visible() {
    let plan = |status: &str, markdown: &str| {
        let main = db(UMCODE_MAIN_SQL);
        add_run(&main, "r", 1);
        let payload = json!({ "markdown": markdown }).to_string();
        add_plan(&main, "p", Some("r"), "proposed_plan", status, &payload);
        let (read, log) = logged(|| read_proposed_plan(&Reader::new(&main), "t").unwrap());
        assert!(!read.unreadable);
        (read.turn, log)
    };
    for status in ["draft", "active"] {
        let turn = plan(status, "# Plan").0.unwrap();
        assert_eq!(
            (turn.role.as_str(), turn.text.as_str()),
            (SYSTEM_ROLE, "# Plan")
        );
    }
    for status in ["completed", "superseded"] {
        assert_eq!(plan(status, "# Plan").0, None);
    }
    for found in [40_000, 100_000] {
        let (turn, log) = plan("active", &"p".repeat(found));
        let text = turn.unwrap().text;
        assert_eq!(text.len(), MAX_PLAN_TEXT_BYTES);
        assert!(text.ends_with(&format!("it had {found} bytes in Umcode.]")));
        assert!(log.contains("umcode_plan_text_capped"), "{log}");
    }
    let secret = plan("active", &format!("use {SECRET}")).0.unwrap();
    assert!(!secret.text.contains("ghp_"));
    let (turn, log) = plan("active", "keep -----BEGIN RSA PRIVATE KEY-----\nabc");
    let turn = turn.unwrap();
    assert!(!turn.fully_scrubbed);
    assert_eq!(turn.text, UNSCRUBBED_MIGRATION_REDACTED);
    assert!(log.contains("umcode_text_redacted"), "{log}");
}
