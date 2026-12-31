// SPDX-License-Identifier: AGPL-3.0-only
//! Preview and commit take the messages of a thread from the same table.

use std::collections::HashMap;

use super::*;
use crate::import::t3::assemble::{Listing, Selection, Source, list, list_and_load};
use crate::import::t3::family::Family;
use crate::import::t3::tests::{add_sub, add_threads};
use crate::import::t3::threads::read_candidates;

const BAD_INDEX: &str = "thread_id, role";
const TIMED_INDEX: &str = "thread_id, created_at, message_id";

fn add_v1(conn: &Connection, thread: &str, text: &str) {
    conn.execute(
        "INSERT INTO projection_thread_messages
           (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
         VALUES (?1 || ?2, ?1, 'user', ?2, 0, '1', '1')",
        [thread, text],
    )
    .unwrap();
}

fn add_v2(conn: &Connection, thread: &str, id: &str, role: &str) {
    conn.execute(
        &format!(
            "INSERT INTO {V2} (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
             VALUES (?2, ?1, ?3, 0, ?2, ?2, '{{\"text\":\"from v2\"}}')"
        ),
        [thread, id, role],
    )
    .unwrap();
}

fn add_child(conn: &Connection) {
    let payload = lineage("t", Some("t"), "subagent", "");
    add_threads(conn, &[("child", "1", &payload)]);
    add_sub(conn, "s", "t", Some("child"));
}

type Commit = (Listing, Vec<LoadedThreadTurns>);

/// The read of a preview and that of a commit of `t`.
fn both(conn: &Connection) -> (Result<Listing, Rejection>, Result<Commit, Rejection>) {
    let schema = Schema::load(conn).unwrap();
    let main = Reader::new(conn);
    let cx = Source {
        main: &main,
        schema: &schema,
        fork: None,
        family: &Family::read(&main, &schema, None),
    };
    let candidates = || read_candidates(&cx, &HashMap::new());
    let selection = Selection {
        ids: vec!["t"],
        max_messages: 40,
    };
    (
        candidates().and_then(|found| list(&cx, found)),
        candidates().and_then(|found| list_and_load(&cx, found, &selection)),
    )
}

fn both_refuse(conn: &Connection) {
    let ((preview, commit), log) = logged(|| both(conn));
    let reasons = [preview.err(), commit.err()].map(|err| format!("{:?}", err.expect("refused")));
    assert!(reasons[0].contains("no message index"), "{}", reasons[0]);
    assert_eq!(reasons[0], reasons[1]);
    assert!(log.contains("umcode_query_refused"), "{log}");
}

/// The counted messages, the texts of the root and those of its agents.
fn both_accept(conn: &Connection) -> (u32, Vec<String>, Vec<String>) {
    let (preview, commit) = both(conn);
    let (preview, (listing, mut loaded)) = (preview.unwrap(), commit.unwrap());
    assert_eq!(preview.threads, listing.threads);
    let turns = loaded.remove(0);
    let agents = turns.tree.map(|tree| tree.agents).unwrap_or_default();
    let text = |turn: MigrationTurn| turn.text;
    (
        listing.threads[0].message_count,
        turns.turns.into_iter().map(text).collect(),
        agents
            .into_iter()
            .flat_map(|agent| agent.turns)
            .map(text)
            .collect(),
    )
}

#[test]
fn a_v2_table_without_rows_of_the_thread_leaves_it_to_v1_whatever_its_index() {
    for index in [BAD_INDEX, TIMED_INDEX, "thread_id"] {
        let conn = indexed(index);
        add_v1(&conn, "t", "from v1");
        // Rows of a thread that is not listed.
        add_v2(&conn, "elsewhere", "e", "user");
        let (count, root, _) = both_accept(&conn);
        assert_eq!((count, root), (1, vec!["from v1".to_owned()]), "{index}");
    }
}

#[test]
fn v2_rows_without_a_usable_order_are_refused_even_when_v1_has_messages() {
    for role in ["user", "system"] {
        let conn = indexed(BAD_INDEX);
        add_v1(&conn, "t", "from v1");
        add_v2(&conn, "t", "m", role);
        both_refuse(&conn);
    }
}

#[test]
fn hidden_v2_rows_leave_the_thread_to_v1_only_within_the_window() {
    for (hidden, count, text) in [(1_000, 1, Some("from v1")), (1_001, 1_001, None)] {
        let conn = indexed(TIMED_INDEX);
        add_v1(&conn, "t", "from v1");
        for at in 0..hidden {
            add_v2(&conn, "t", &format!("m{at:04}"), "system");
        }
        let (counted, root, _) = both_accept(&conn);
        assert_eq!(counted, count);
        assert_eq!(root.iter().any(|root| root == "from v1"), text.is_some());
    }
}

#[test]
fn the_messages_of_a_child_agent_follow_the_same_choice() {
    let conn = indexed(BAD_INDEX);
    add_child(&conn);
    add_v1(&conn, "t", "root text");
    add_v1(&conn, "child", "child text");
    let (count, root, agents) = both_accept(&conn);
    assert_eq!((count, root), (1, vec!["root text".to_owned()]));
    assert_eq!(agents[0], "child text");

    add_v2(&conn, "child", "m", "user");
    both_refuse(&conn);
}

#[test]
fn a_message_table_without_texts_is_skipped_with_a_warning_by_both() {
    let conn = indexed(TIMED_INDEX);
    add_v2(&conn, "t", "m", "user");
    add_v1(&conn, "t", "from v1");
    conn.execute_batch(&format!(
        "ALTER TABLE {V2} RENAME COLUMN payload_json TO body_json;"
    ))
    .unwrap();
    let ((count, root, _), log) = logged(|| both_accept(&conn));
    assert_eq!((count, root), (1, vec!["from v1".to_owned()]));
    let warning = "\"umcode_message_columns_missing\" query=\"messages_v2\"";
    assert!(log.contains(warning), "{log}");
}
