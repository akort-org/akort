// SPDX-License-Identifier: AGPL-3.0-only

use rusqlite::Connection;

mod choice;

use super::order::message_order;
use super::*;
use crate::import::snapshots::MAX_RECORD_BYTES;
use crate::import::t3::tests::logs::logged;
use crate::import::t3::tests::{lineage, umcode_db};

const V2: &str = "orchestration_v2_projection_messages";
const WARNING: &str = "reason=\"umcode_message_order_by_rowid\"";
const ROOMY: TurnShare = TurnShare {
    turns: 40,
    bytes: 1 << 20,
};

/// The real schema whose V2 messages have only this index on every row of a thread.
fn indexed(columns: &str) -> Connection {
    let conn = umcode_db(&[("t", "1", &lineage("t", None, "", ""))]);
    conn.execute_batch(&format!(
        "DROP INDEX {V2}_thread_created_idx; CREATE INDEX only ON {V2}({columns});"
    ))
    .unwrap();
    conn
}

fn add(conn: &Connection, id: &str, at: &str, text: &str) {
    conn.execute(
        &format!(
            "INSERT INTO {V2} (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
             VALUES (?1, 't', 'user', 0, ?2, ?2, json_object('text', ?3))"
        ),
        [id, at, text],
    )
    .unwrap();
}

fn load(conn: &Connection, share: &TurnShare) -> (Result<Vec<String>, Rejection>, String) {
    let schema = Schema::load(conn).unwrap();
    let (loaded, log) = logged(|| load_one_thread(&Reader::new(conn), &schema, "t", share));
    let texts = loaded.map(|loaded| loaded.turns.into_iter().map(|turn| turn.text).collect());
    (texts, log)
}

fn plan(conn: &Connection, sql: &str) -> Vec<String> {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let mut rows = stmt.raw_query();
    let mut lines = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        lines.push(row.get("detail").unwrap());
    }
    lines
}

#[test]
fn every_index_shape_gives_its_most_chronological_order_without_a_sort() {
    for (columns, order, by_rowid) in [
        (
            "thread_id, created_at, message_id",
            "created_at DESC, message_id DESC",
            false,
        ),
        (
            "thread_id, created_at DESC, message_id DESC",
            "created_at DESC, message_id DESC",
            false,
        ),
        (
            "thread_id, created_at, message_id DESC",
            "created_at DESC, message_id ASC",
            false,
        ),
        (
            "thread_id, created_at DESC, message_id",
            "created_at DESC, message_id ASC",
            false,
        ),
        (
            "thread_id, created_at",
            "created_at DESC, rowid DESC",
            false,
        ),
        (
            "thread_id, created_at DESC",
            "created_at DESC, rowid ASC",
            false,
        ),
        ("thread_id, created_at, role", "created_at DESC", false),
        ("thread_id", "rowid DESC", true),
        ("thread_id DESC", "rowid DESC", true),
    ] {
        let conn = indexed(columns);
        let schema = Schema::load(&conn).unwrap();
        let found = message_order(&schema, V2).expect(columns);
        assert_eq!(
            (found.sql.as_str(), found.by_rowid),
            (order, by_rowid),
            "{columns}"
        );
        let source = message_sources(&schema, 9).remove(0);
        let lines = plan(&conn, source.newest.as_ref().unwrap());
        assert_eq!(lines.len(), 1, "{columns}: {lines:?}");
        assert!(lines[0].starts_with("SEARCH"), "{columns}: {lines:?}");
    }
}

#[test]
fn the_time_order_wins_over_the_row_order_when_both_have_an_index() {
    let conn = indexed("thread_id");
    conn.execute_batch(&format!(
        "CREATE INDEX timed ON {V2}(thread_id, created_at);"
    ))
    .unwrap();
    let schema = Schema::load(&conn).unwrap();
    let order = message_order(&schema, V2).unwrap();
    assert_eq!(order.sql, "created_at DESC, rowid DESC");
    let newest = message_sources(&schema, 9).remove(0).newest.unwrap();
    let lines = plan(&conn, &newest);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains(" timed "), "{lines:?}");
}

#[test]
fn an_index_without_a_usable_order_refuses_the_preview_and_the_load() {
    for columns in [
        "thread_id, role",
        "thread_id, lower(created_at)",
        "thread_id, created_at COLLATE NOCASE",
        "created_at, thread_id",
    ] {
        let conn = indexed(columns);
        add(&conn, "m", "1", "hi");
        let schema = Schema::load(&conn).unwrap();
        assert_eq!(message_order(&schema, V2), None, "{columns}");
        let (loaded, log) = load(&conn, &ROOMY);
        assert!(loaded.is_err(), "{columns}");
        assert!(log.contains("umcode_query_refused"), "{columns}: {log}");
        let counted =
            super::super::threads::count_thread_messages(&Reader::new(&conn), &schema, "t");
        assert!(counted.is_err(), "{columns}");
    }
}

#[test]
fn messages_inserted_in_time_order_load_the_same_from_either_index() {
    let loads = ["thread_id, created_at, message_id", "thread_id"].map(|columns| {
        let conn = indexed(columns);
        for at in 0..30 {
            // The id order is not the time order.
            let id = format!("m{:02}", (at * 7) % 30);
            add(&conn, &id, &format!("{at:02}"), &format!("text {at}"));
        }
        let small = TurnShare {
            turns: 40,
            bytes: 32,
        };
        let few = TurnShare { turns: 4, ..ROOMY };
        [ROOMY, few, small].map(|share| load(&conn, &share).0.unwrap())
    });
    assert_eq!(loads[0], loads[1]);
    assert_eq!(loads[0][1], ["text 26", "text 27", "text 28", "text 29"]);
    assert_eq!(loads[0][2].len(), 4, "32 bytes hold four texts");
}

#[test]
fn the_row_order_is_reported_once_per_scan_and_only_when_it_was_used() {
    for (columns, reports) in [
        ("thread_id, created_at, message_id", 0),
        ("thread_id, created_at", 0),
        ("thread_id", 1),
    ] {
        let conn = indexed(columns);
        let (_, log) = load(&conn, &ROOMY);
        assert!(!log.contains(WARNING), "no message was read: {log}");
        add(&conn, "a", "2", "later");
        add(&conn, "b", "1", "earlier");
        let schema = Schema::load(&conn).unwrap();
        let ((), log) = logged(|| {
            let reader = Reader::new(&conn);
            for _ in 0..3 {
                load_one_thread(&reader, &schema, "t", &ROOMY).unwrap();
            }
        });
        assert_eq!(log.matches(WARNING).count(), reports, "{columns}: {log}");
        if reports > 0 {
            assert!(log.contains("query=\"messages_v2\" count=3"), "{log}");
        }
        let expected = if reports > 0 {
            ["later", "earlier"]
        } else {
            ["earlier", "later"]
        };
        assert_eq!(load(&conn, &ROOMY).0.unwrap(), expected, "{columns}");
    }
}

#[test]
fn a_payload_over_the_record_limit_is_measured_without_loading_it() {
    let conn = indexed("thread_id, created_at, message_id");
    add(&conn, "1", "1", "small");
    add(&conn, "2", "2", &"x".repeat(MAX_RECORD_BYTES + 1));
    // Loading a longer value than this fails the statement.
    conn.set_limit(rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH, 100_000)
        .unwrap();
    let (loaded, _) = load(&conn, &ROOMY);
    assert_eq!(
        loaded.unwrap(),
        ["small", "1 message could not be read, so not imported."]
    );
}
