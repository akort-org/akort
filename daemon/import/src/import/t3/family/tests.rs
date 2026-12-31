// SPDX-License-Identifier: AGPL-3.0-only

mod partial;
mod property;
mod recovery;

use std::collections::HashSet;

use rusqlite::Connection;

use super::evidence::Caps;
use super::*;
use crate::import::t3::fork_db::ForkShape;
use crate::import::t3::tests::logs::logged;
use crate::import::t3::tests::{lineage, umcode_db};
use crate::import::test_support::UMCODE_FORK_SQL;

const BARE: &str = "{}";
const DELEGATED: &str = "thread:delegated-task:one";

fn fork_db(sql: &str) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(UMCODE_FORK_SQL).unwrap();
    conn.execute_batch(sql).unwrap();
    conn
}

fn member(conn: &Connection, id: &str, parent: &str, root: &str, end: Option<&str>) {
    conn.execute(
        "INSERT INTO fork_orch_members (thread_id, root_thread_id, parent_thread_id, depth, kind, source,
           created_at, ended_at, deleted_at)
         VALUES (?1, ?3, ?2, 1, 'subagent', 'delegate', '1', ?4, ?4)",
        rusqlite::params![id, parent, root, end],
    )
    .unwrap();
}

fn sub(conn: &Connection, id: &str, parent: &str, child: &str, started: Option<&str>) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
           provider, child_thread_id, origin, status, started_at, updated_at, payload_json)
         VALUES (?1, ?2, 'n', 'claude', ?3, 'app', 'completed', ?4, '1', '{}')",
        rusqlite::params![id, parent, child, started],
    )
    .unwrap();
}

fn message(conn: &Connection, thread: &str) {
    conn.execute(
        "INSERT INTO orchestration_v2_projection_messages
           (message_id, thread_id, role, streaming, created_at, updated_at, payload_json)
         VALUES ('m-' || ?1, ?1, 'user', 0, '1', '1', '{}')",
        [thread],
    )
    .unwrap();
}

fn v1(conn: &Connection, thread: &str) {
    conn.execute(
        "INSERT INTO projection_threads (thread_id, project_id, title, created_at, updated_at)
         VALUES (?1, 'p', 'T', '1', '1')",
        [thread],
    )
    .unwrap();
}

fn read_within(main: &Connection, fork: Option<&Connection>, caps: Caps) -> (Family, String) {
    let schema = Schema::load(main).unwrap();
    logged(|| {
        let reader = Reader::new(main);
        let fork = fork.map(|conn| Reader::beside(conn, &reader));
        let shape = ForkShape {
            member_links: true,
            ..ForkShape::default()
        };
        let fork = fork.as_ref().map(|reader| Fork { reader, shape });
        Family::read_within(&reader, &schema, fork.as_ref(), caps)
    })
}

/// A read that finds everything and has nothing to warn about.
fn read(main: &Connection, fork: Option<&Connection>) -> Family {
    let (family, log) = read_within(main, fork, Caps::DEFAULT);
    assert!(family.is_complete());
    assert!(!log.contains("umcode_"), "{log}");
    family
}

/// `(child, parent)` of each descendant, in the order of the index.
fn tree<'f>(family: &'f Family, top: &str) -> Vec<(&'f str, &'f str)> {
    let kin = family.children_of(top).iter();
    kin.map(|kin| (kin.id.as_str(), kin.parent.as_str()))
        .collect()
}

/// The log of `count` parents that lost a child to another tree.
fn elsewhere(count: usize) -> String {
    format!("reason=\"umcode_child_placed_elsewhere\" count={count}\n")
}

fn unplaced(family: &Family, imported: &[&str]) -> String {
    let imported: HashSet<&str> = imported.iter().copied().collect();
    logged(|| family.report_unplaced(&imported)).1
}

#[test]
fn each_kind_of_evidence_alone_makes_a_child_and_names_its_parent() {
    type Seed = fn(&Connection, &Connection);
    let cases: [(&str, String, Seed); 8] = [
        ("parent", lineage("", Some("r"), "", ""), |_, _| {}),
        ("both", lineage("r", Some("r"), "subagent", ""), |_, _| {}),
        ("other word", lineage("r", None, "cousin", ""), |_, _| {}),
        ("root", lineage("r", None, "", ""), |_, _| {}),
        ("member parent", BARE.to_owned(), |_, fork| {
            member(fork, "c", "r", "gone", None);
        }),
        ("member root", BARE.to_owned(), |_, fork| {
            member(fork, "c", "gone", "r", None);
        }),
        ("subagent row", BARE.to_owned(), |main, _| {
            sub(main, "s", "r", "c", None);
        }),
        ("explicit top", lineage("c", None, "", ""), |main, _| {
            sub(main, "s", "r", "c", None);
        }),
    ];
    for (name, payload, seed) in cases {
        let main = umcode_db(&[
            ("r", "1", &lineage("r", None, "", "")),
            ("c", "1", &payload),
        ]);
        let fork = fork_db("");
        seed(&main, &fork);
        let family = read(&main, Some(&fork));
        assert!(family.is_child("c") && !family.is_child("r"), "{name}");
        assert_eq!(tree(&family, "r"), [("c", "r")], "{name}");
        assert_eq!(family.owner_of("c"), Some("r"), "{name}");
        assert_eq!(family.owner_of("r"), None);
        let kin = &family.children_of("r")[0];
        assert_eq!(
            (kin.relation, kin.row, kin.deleted),
            (Relation::Subagent, RowSource::V2, false)
        );
        assert_eq!(unplaced(&family, &["r"]), "");
    }
}

#[test]
fn a_lineage_parent_is_enough_without_a_root_index() {
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("c", "1", &lineage("", Some("r"), "subagent", "")),
    ]);
    main.execute_batch("DROP INDEX orchestration_v2_projection_threads_root_thread_idx;")
        .unwrap();
    assert_eq!(tree(&read(&main, None), "r"), [("c", "r")]);
}

#[test]
fn a_bare_delegated_id_is_an_unplaced_child_in_every_table() {
    let main = umcode_db(&[(DELEGATED, "1", BARE)]);
    v1(&main, "thread:delegated-task:old");
    let family = read(&main, None);
    for id in [DELEGATED, "thread:delegated-task:old"] {
        assert!(family.is_child(id), "{id}");
        assert_eq!(family.owner_of(id), None);
        assert!(!family.is_ambiguous(id));
    }
    let log = unplaced(&family, &[]);
    assert!(
        log.contains("reason=\"umcode_child_without_parent\" count=2"),
        "{log}"
    );
    assert_eq!(log.lines().count(), 1, "{log}");
}

#[test]
fn a_database_of_messages_alone_hides_delegated_tasks_and_keeps_the_rest() {
    let main = Connection::open_in_memory().unwrap();
    main.execute_batch(&format!(
        "CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT);
         CREATE INDEX by_thread ON projection_thread_messages(thread_id);
         INSERT INTO projection_thread_messages VALUES ('1', '{DELEGATED}', 'user', 'a'),
           ('2', '{DELEGATED}', 'user', 'b'), ('3', 'real', 'user', 'c'), ('4', 'kid', 'user', 'd');"
    ))
    .unwrap();
    let fork = fork_db("");
    member(&fork, "kid", "real", "real", None);
    let family = read(&main, Some(&fork));
    assert!(family.is_child(DELEGATED) && family.is_child("kid"));
    assert!(!family.is_child("real") && !family.is_ambiguous("real"));
    assert_eq!(tree(&family, "real"), [("kid", "real")]);
    assert_eq!(family.children_of("real")[0].row, RowSource::Messages);
    let log = unplaced(&family, &["real"]);
    assert!(
        log.contains("reason=\"umcode_child_without_parent\" count=1"),
        "{log}"
    );
}

#[test]
fn a_root_that_is_not_imported_is_reported_with_its_reason() {
    let child = |root: &str| lineage(root, Some(root), "subagent", "");
    let main = umcode_db(&[
        ("archived", "1", BARE),
        ("deleted", "1", BARE),
        ("cut", "1", BARE),
        ("taken", "1", BARE),
        ("a", "1", &child("archived")),
        ("d", "1", &child("deleted")),
        ("c1", "1", &child("cut")),
        ("c2", "1", &child("cut")),
        ("t", "1", &child("taken")),
        ("gone", "1", &child("cut")),
        (
            "side",
            "1",
            &lineage("cut", Some("cut"), "fork", ",\"sideChat\":true"),
        ),
    ]);
    main.execute_batch(
        "UPDATE orchestration_v2_projection_threads SET archived_at = '1' WHERE thread_id = 'archived';
         UPDATE orchestration_v2_projection_threads SET deleted_at = '1' WHERE thread_id IN ('deleted', 'gone');",
    )
    .unwrap();
    let family = read(&main, None);
    assert_eq!(family.owner_of("a"), Some("archived"));
    let log = unplaced(&family, &["taken"]);
    for warned in [
        "reason=\"umcode_child_root_archived_or_deleted\" count=2",
        "reason=\"umcode_child_root_over_limit\" count=2",
    ] {
        assert!(log.contains(warned), "{warned}: {log}");
    }
    assert_eq!(log.lines().count(), 2, "{log}");
}

#[test]
fn of_competing_subagent_rows_the_latest_start_then_the_greatest_id_wins() {
    let main = umcode_db(&[
        ("old", "1", BARE),
        ("new", "1", BARE),
        ("tie", "1", BARE),
        ("c", "1", BARE),
    ]);
    sub(&main, "z", "old", "c", None);
    sub(&main, "y", "old", "c", Some("1"));
    sub(&main, "a", "new", "c", Some("2"));
    let (family, log) = read_within(&main, None, Caps::DEFAULT);
    assert_eq!(family.owner_of("c"), Some("new"));
    assert!(log.contains(&elsewhere(1)), "{log}");
    sub(&main, "b", "tie", "c", Some("2"));
    let (family, log) = read_within(&main, None, Caps::DEFAULT);
    assert!(log.contains(&elsewhere(2)), "{log}");
    assert_eq!(family.owner_of("c"), Some("tie"));
    assert!(tree(&family, "new").is_empty());
}

#[test]
fn conflicting_parents_across_two_tops_give_one_place_by_strength() {
    let main = umcode_db(&[
        ("a", "1", BARE),
        ("b", "1", BARE),
        ("by-lineage", "1", &lineage("b", Some("a"), "subagent", "")),
        ("by-member", "1", &lineage("b", None, "subagent", "")),
        ("by-row", "1", &lineage("b", None, "subagent", "")),
        ("by-root", "1", &lineage("a", Some("gone"), "subagent", "")),
    ]);
    let fork = fork_db("");
    member(&fork, "by-lineage", "b", "b", None);
    member(&fork, "by-member", "a", "b", None);
    member(&fork, "by-root", " ", "b", None);
    sub(&main, "s1", "b", "by-lineage", Some("1"));
    sub(&main, "s2", "b", "by-member", Some("1"));
    sub(&main, "s3", "a", "by-row", Some("1"));
    let (family, log) = read_within(&main, Some(&fork), Caps::DEFAULT);
    assert!(log.contains(&elsewhere(2)), "{log}");
    let ids = ["by-lineage", "by-member", "by-root", "by-row"];
    assert_eq!(tree(&family, "a"), ids.map(|id| (id, "a")));
    assert!(tree(&family, "b").is_empty());
}

#[test]
fn a_child_that_an_archived_root_also_names_is_a_logged_conflict() {
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("dead", "1", BARE),
        ("f", "1", &lineage("r", Some("r"), "fork", "")),
        ("c", "1", &lineage("r", Some("r"), "subagent", "")),
        ("of-fork", "1", &lineage("r", Some("f"), "subagent", "")),
    ]);
    read(&main, None);
    main.execute_batch(
        "UPDATE orchestration_v2_projection_threads SET archived_at = '1' WHERE thread_id = 'dead';",
    )
    .unwrap();
    sub(&main, "s1", "dead", "c", Some("1"));
    sub(&main, "s2", "dead", "c", Some("2"));
    let (family, log) = read_within(&main, None, Caps::DEFAULT);
    assert_eq!(family.owner_of("c"), Some("r"));
    assert!(log.contains(&elsewhere(1)), "{log}");
}

#[test]
fn a_self_link_names_no_parent() {
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("alone", "1", BARE),
        ("c", "1", &lineage("r", Some("c"), "subagent", "")),
    ]);
    sub(&main, "s1", "alone", "alone", Some("1"));
    sub(&main, "s2", "c", "c", Some("1"));
    let fork = fork_db("");
    member(&fork, "c", "c", "c", None);
    let family = read(&main, Some(&fork));
    assert!(!family.is_child("alone"), "it does not make a child either");
    assert_eq!(tree(&family, "r"), [("c", "r")]);
}

#[test]
fn a_cycle_attaches_to_the_root_its_members_name_or_stays_unplaced() {
    let link = |root: &str, parent: &str| lineage(root, Some(parent), "subagent", "");
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("a", "1", &link("a", "b")),
        ("b", "1", &link("r", "a")),
        ("below", "1", &link("a", "a")),
        ("x", "1", &link("x", "y")),
        ("y", "1", &link("y", "x")),
        ("under", "1", &link("x", "y")),
    ]);
    let family = read(&main, None);
    assert_eq!(tree(&family, "r"), [("b", "r"), ("a", "b"), ("below", "a")]);
    for id in ["x", "y", "under"] {
        assert!(family.is_child(id));
        assert_eq!(family.owner_of(id), None, "{id}");
    }
    let log = unplaced(&family, &["r"]);
    assert!(log.contains("umcode_child_without_parent"), "{log}");
    assert!(log.contains("count=3"), "{log}");
}

#[test]
fn a_rootless_lineage_cycle_takes_the_root_whose_subagent_row_names_it() {
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("a", "1", &lineage("a", Some("b"), "subagent", "")),
        ("b", "1", &lineage("b", Some("a"), "subagent", "")),
    ]);
    sub(&main, "s", "r", "b", Some("1"));
    assert_eq!(tree(&read(&main, None), "r"), [("b", "r"), ("a", "b")]);
}

#[test]
fn a_cycle_that_names_another_cycle_follows_it_once_that_is_placed() {
    let link = |root: &str, parent: &str| lineage(root, Some(parent), "subagent", "");
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("a1", "1", &link("z1", "a2")),
        ("a2", "1", &link("a2", "a1")),
        ("z1", "1", &link("r", "z2")),
        ("z2", "1", &link("a1", "z1")),
    ]);
    let family = read(&main, None);
    assert_eq!(
        tree(&family, "r"),
        [("z1", "r"), ("a1", "z1"), ("z2", "z1"), ("a2", "a1")]
    );
}

#[test]
fn a_bare_delegated_lead_takes_the_root_its_child_names() {
    let main = umcode_db(&[
        ("r", "1", BARE),
        (DELEGATED, "1", BARE),
        ("kid", "1", &lineage("r", Some(DELEGATED), "subagent", "")),
    ]);
    let family = read(&main, None);
    assert_eq!(tree(&family, "r"), [(DELEGATED, "r"), ("kid", DELEGATED)]);
    assert_eq!(unplaced(&family, &["r"]), "");

    let main = umcode_db(&[
        ("r", "1", BARE),
        (DELEGATED, "1", BARE),
        ("kid", "1", &lineage("", Some(DELEGATED), "subagent", "")),
    ]);
    let fork = fork_db("");
    member(&fork, "kid", DELEGATED, "r", None);
    let family = read(&main, Some(&fork));
    assert_eq!(tree(&family, "r"), [(DELEGATED, "r"), ("kid", DELEGATED)]);
}

#[test]
fn of_members_that_name_different_roots_the_nearest_then_the_smallest_id_wins() {
    let link = |root: &str, parent: &str| lineage(root, Some(parent), "subagent", "");
    let deep = link("far", "z");
    let mut threads = vec![
        ("far", "1", BARE.to_owned()),
        ("one", "1", BARE.to_owned()),
        ("two", "1", BARE.to_owned()),
        (DELEGATED, "1", BARE.to_owned()),
        ("a", "1", deep),
        ("z", "1", link("two", DELEGATED)),
    ];
    let place = |threads: &[(&str, &str, String)]| {
        let rows: Vec<_> = threads
            .iter()
            .map(|(id, at, payload)| (*id, *at, payload.as_str()))
            .collect();
        let family = read(&umcode_db(&rows), None);
        family.owner_of("a").map(str::to_owned)
    };
    assert_eq!(place(&threads).as_deref(), Some("two"), "nearest");
    threads.push(("m", "1", link("one", DELEGATED)));
    assert_eq!(place(&threads).as_deref(), Some("one"), "smallest id");
}

#[test]
fn a_component_without_root_evidence_stays_unplaced_and_is_logged() {
    let main = umcode_db(&[
        ("r", "1", BARE),
        (DELEGATED, "1", BARE),
        (
            "kid",
            "1",
            &lineage("gone", Some(DELEGATED), "subagent", ""),
        ),
    ]);
    let family = read(&main, None);
    for id in [DELEGATED, "kid"] {
        assert!(family.is_child(id));
        assert_eq!(family.owner_of(id), None, "{id}");
    }
    let log = unplaced(&family, &["r"]);
    assert!(
        log.contains("reason=\"umcode_child_without_parent\" count=2"),
        "{log}"
    );
}

#[test]
fn a_cycle_takes_the_root_that_a_thread_below_it_names() {
    let link = |root: &str, parent: &str| lineage(root, Some(parent), "subagent", "");
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("a", "1", &link("a", "b")),
        ("b", "1", &link("b", "a")),
        ("below", "1", &link("r", "b")),
    ]);
    assert_eq!(
        tree(&read(&main, None), "r"),
        [("b", "r"), ("a", "b"), ("below", "b")]
    );
}

#[test]
fn a_fork_stays_a_top_whatever_names_it_and_a_side_chat_is_kin() {
    let side = lineage("r", Some("r"), "fork", ",\"sideChat\":true");
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("f", "1", &lineage("r", Some("r"), "fork", "")),
        ("c", "1", &lineage("r", Some("f"), "subagent", "")),
        ("side", "1", &side),
        ("below", "1", &lineage("r", Some("side"), "subagent", "")),
    ]);
    sub(&main, "s", "r", "f", Some("1"));
    let fork = fork_db("");
    member(&fork, "f", "r", "r", None);
    let family = read(&main, Some(&fork));
    assert!(!family.is_child("f") && family.is_child("side"));
    assert_eq!(tree(&family, "f"), [("c", "f")]);
    assert_eq!(tree(&family, "r"), [("side", "r"), ("below", "side")]);
    assert_eq!(family.children_of("r")[0].relation, Relation::SideChat);
}

#[test]
fn a_schema_without_a_payload_uses_the_other_evidence() {
    let main = Connection::open_in_memory().unwrap();
    main.execute_batch(&format!(
        "CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY);
         CREATE TABLE orchestration_v2_projection_subagents
           (subagent_id TEXT PRIMARY KEY, thread_id TEXT, child_thread_id TEXT);
         INSERT INTO orchestration_v2_projection_threads VALUES ('r'), ('c'), ('{DELEGATED}');
         INSERT INTO orchestration_v2_projection_subagents VALUES ('s', 'r', 'c');"
    ))
    .unwrap();
    let family = read(&main, None);
    assert_eq!(tree(&family, "r"), [("c", "r")]);
    assert!(family.is_child(DELEGATED));
}

#[test]
fn three_levels_of_mixed_evidence_and_tables_come_parents_first() {
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("z", "1", &lineage("r", Some("r"), "subagent", "")),
    ]);
    v1(&main, "m");
    v1(&main, "z");
    message(&main, "a");
    let fork = fork_db("");
    member(&fork, "m", "z", "r", Some("2"));
    member(&fork, "a", "m", "r", Some("2"));
    let family = read(&main, Some(&fork));
    assert_eq!(tree(&family, "r"), [("z", "r"), ("m", "z"), ("a", "m")]);
    let kin: Vec<_> = family.children_of("r").iter().collect();
    let rows: Vec<_> = kin.iter().map(|kin| (kin.row, kin.deleted)).collect();
    assert_eq!(
        rows,
        [
            (RowSource::V2, false),
            (RowSource::V1, false),
            (RowSource::Messages, true),
        ],
        "only a thread without a row takes the deletion of its member row"
    );
}

#[test]
fn a_parent_that_exists_only_in_messages_counts_and_an_absent_one_does_not() {
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("c", "1", &lineage("r", Some("quiet"), "subagent", "")),
        ("d", "1", &lineage("r", Some("absent"), "subagent", "")),
    ]);
    message(&main, "quiet");
    let family = read(&main, None);
    assert_eq!(tree(&family, "quiet"), [("c", "quiet")]);
    assert_eq!(tree(&family, "r"), [("d", "r")]);
    assert!(!family.is_child("quiet"));
    let log = unplaced(&family, &["r"]);
    assert!(
        log.contains("reason=\"umcode_child_root_without_row\" count=1"),
        "{log}"
    );

    let fork = fork_db("");
    member(&fork, "quiet", "r", "r", None);
    let family = read(&main, Some(&fork));
    assert_eq!(
        tree(&family, "r"),
        [("d", "r"), ("quiet", "r"), ("c", "quiet")]
    );
}

#[test]
fn a_named_thread_that_exists_nowhere_is_no_child() {
    let main = umcode_db(&[("r", "1", BARE)]);
    sub(&main, "s", "r", "nowhere", Some("1"));
    let fork = fork_db("");
    member(&fork, DELEGATED, "r", "r", None);
    let family = read(&main, Some(&fork));
    for id in ["nowhere", DELEGATED] {
        assert!(!family.is_child(id) && !family.is_ambiguous(id), "{id}");
    }
    assert!(family.children_of("r").is_empty());
}

#[test]
fn an_empty_family_is_complete_and_knows_nobody() {
    let family = Family::default();
    assert!(family.is_complete() && !family.is_child("x") && !family.is_ambiguous("x"));
    assert!(family.children_of("x").is_empty() && family.owner_of("x").is_none());
    assert_eq!(unplaced(&family, &[]), "");
}
