// SPDX-License-Identifier: AGPL-3.0-only
//! What a cap, a refused read or a failed read leaves behind.

use std::collections::HashMap;

use super::*;
use akort_daemon_kernel::test_support::TempDir;

use crate::import::snapshots::{T3_DB, scan};
use crate::import::source::SourceKind;
use crate::import::t3::assemble::Source;
use crate::import::t3::reader::MAX_ID_BYTES;
use crate::import::t3::tests::add_threads;
use crate::import::t3::threads::read_candidates;
use crate::import::test_support::UMCODE_MAIN_SQL;

const NO_CHILD_INDEX: &str = "DROP INDEX orchestration_v2_projection_subagents_child_thread_idx;";

/// Text that is no UTF-8, so the row cannot be decoded.
const BAD_MEMBER: &str =
    "UPDATE fork_orch_members SET parent_thread_id = CAST(x'ff' AS TEXT) WHERE thread_id = 'b';";

fn top(id: &str) -> String {
    lineage(id, None, "", "")
}

/// Root `r` with children `a` and `x`, both explicit tops that only a subagent row names.
fn named_tops() -> Connection {
    let main = umcode_db(&[
        ("r", "1", &top("r")),
        ("a", "1", &top("a")),
        ("x", "1", &top("x")),
        ("f", "1", &lineage("r", Some("r"), "fork", "")),
    ]);
    sub(&main, "s1", "r", "a", Some("1"));
    sub(&main, "s2", "a", "x", Some("1"));
    main
}

#[test]
fn a_read_that_ends_exactly_at_a_cap_is_complete_and_one_more_row_is_not() {
    let main = named_tops();
    let fork = fork_db("");
    member(&fork, "a", "r", "r", None);
    member(&fork, "x", "a", "r", None);
    let exact = Caps {
        threads: 4,
        members: 2,
        subs: 2,
        page: 1,
        ..Caps::DEFAULT
    };
    let (family, log) = read_within(&main, Some(&fork), exact);
    assert!(family.is_complete(), "{log}");
    assert!(!log.contains("umcode_"), "{log}");
    assert_eq!(tree(&family, "r"), [("a", "r"), ("x", "a")]);

    for (caps, query) in [
        (
            Caps {
                threads: 3,
                ..exact
            },
            "family_threads_v2",
        ),
        (
            Caps {
                members: 1,
                ..exact
            },
            "family_members",
        ),
        (Caps { subs: 1, ..exact }, "family_subagents"),
    ] {
        let (family, log) = read_within(&main, Some(&fork), caps);
        assert!(!family.is_complete(), "{query}");
        assert!(log.contains("umcode_family_incomplete"), "{log}");
        let capped = format!("reason=\"umcode_family_capped\" query=\"{query}\"");
        assert!(log.contains(&capped), "{log}");
        assert_eq!(tree(&family, "r"), [("a", "r"), ("x", "a")], "{query}");
    }
}

#[test]
fn an_explicit_top_beyond_the_cap_is_found_by_the_child_index_or_is_ambiguous() {
    let main = named_tops();
    let caps = Caps {
        subs: 1,
        ..Caps::DEFAULT
    };
    let (family, log) = read_within(&main, None, caps);
    assert_eq!(tree(&family, "r"), [("a", "r"), ("x", "a")]);
    assert!(!family.is_ambiguous("r") && !family.is_ambiguous("x"));
    assert!(!family.is_complete());
    assert!(
        log.contains("reason=\"umcode_family_incomplete\" count=0"),
        "{log}"
    );

    main.execute_batch(NO_CHILD_INDEX).unwrap();
    let (family, log) = read_within(&main, None, caps);
    assert!(!family.is_child("x"));
    assert!(family.is_ambiguous("x") && family.is_ambiguous("r"));
    assert!(family.is_child("a") && family.is_ambiguous("a"));
    assert!(
        family.owner_of("a").is_none(),
        "another row may name a later parent"
    );
    assert!(!family.is_ambiguous("f"), "a fork is a top in any case");
    assert!(
        log.contains("reason=\"umcode_family_incomplete\" count=3"),
        "{log}"
    );
    let log = unplaced(&family, &[]);
    assert!(
        log.contains("reason=\"umcode_child_ambiguous\" count=1"),
        "{log}"
    );
}

#[test]
fn a_member_beyond_the_cap_is_looked_up_with_the_parents_it_names() {
    let main = umcode_db(&[("r", "1", &top("r")), ("z", "1", &top("z"))]);
    message(&main, "middle");
    let fork = fork_db("");
    for id in ["a", "middle", "z"] {
        let parent = if id == "z" { "middle" } else { "r" };
        member(&fork, id, parent, "r", None);
    }
    let caps = Caps {
        members: 1,
        ..Caps::DEFAULT
    };
    let (family, _) = read_within(&main, Some(&fork), caps);
    assert_eq!(tree(&family, "r"), [("middle", "r"), ("z", "middle")]);
    assert!(!family.is_ambiguous("r") && !family.is_complete());
}

#[test]
fn an_unread_thread_past_the_list_limit_is_ambiguous_and_an_unread_parent_is_looked_up() {
    let main = umcode_db(&[
        ("unseen", "1", &top("unseen")),
        ("r", "1", &top("r")),
        ("c", "1", &lineage("r", Some("r"), "subagent", "")),
    ]);
    v1(&main, "r");
    let caps = Caps {
        threads: 1,
        candidates: 0,
        ..Caps::DEFAULT
    };
    let (family, _) = read_within(&main, None, caps);
    assert_eq!(tree(&family, "r"), [("c", "r")]);
    assert!(family.is_ambiguous("unseen") && !family.is_ambiguous("r"));
    assert!(!family.is_child("unseen"));
    assert!(
        family.is_child(DELEGATED),
        "an unread delegated id still tells"
    );
}

#[test]
fn a_v1_row_gives_way_to_the_v2_row_that_was_not_read() {
    let main = umcode_db(&[
        ("c", "1", &lineage("r", Some("r"), "subagent", "")),
        ("r", "1", &top("r")),
    ]);
    v1(&main, "c");
    let caps = Caps {
        threads: 1,
        ..Caps::DEFAULT
    };
    let (family, _) = read_within(&main, None, caps);
    assert_eq!(tree(&family, "r"), [("c", "r")]);
    assert_eq!(family.children_of("r")[0].row, RowSource::V2);
}

#[test]
fn a_member_table_that_cannot_be_read_at_all_leaves_the_main_database_to_decide() {
    let main = named_tops();
    let schema = Schema::load(&main).unwrap();
    for (damage, reason) in [
        (
            "ALTER TABLE fork_orch_members RENAME COLUMN deleted_at TO x;",
            "umcode_query_failed",
        ),
        (
            "ALTER TABLE fork_orch_members RENAME TO moved;
             CREATE TABLE fork_orch_members AS SELECT * FROM moved;",
            "umcode_query_refused",
        ),
    ] {
        let conn = fork_db(damage);
        let ((), log) = logged(|| {
            let reader = Reader::new(&main);
            let beside = Reader::beside(&conn, &reader);
            let shape = ForkShape {
                member_links: true,
                ..ForkShape::default()
            };
            let fork = Fork {
                reader: &beside,
                shape,
            };
            let family = Family::read(&reader, &schema, Some(&fork));
            assert!(family.is_complete());
            assert!(!family.is_child("r") && !family.is_ambiguous("r"));
            assert_eq!(tree(&family, "r"), [("a", "r"), ("x", "a")]);
            assert!(beside.failed_any(), "this sets the fork marker");
            let cx = Source {
                main: &reader,
                schema: &schema,
                fork: Some(fork),
                family: &family,
            };
            let listed = read_candidates(&cx, &HashMap::new()).unwrap().threads;
            let ids: Vec<_> = listed.into_iter().map(|c| c.thread.thread_id).collect();
            assert_eq!(ids, ["f", "r"]);
        });
        assert!(log.contains(reason), "{log}");
        assert!(!log.contains("umcode_family_incomplete"), "{log}");
    }
}

#[test]
fn a_member_read_that_breaks_off_after_a_page_is_partial() {
    let main = umcode_db(&[("r", "1", &top("r")), ("b", "1", &top("b"))]);
    let fork = fork_db("");
    member(&fork, "a", "r", "r", None);
    member(&fork, "b", "r", "r", None);
    fork.execute_batch(BAD_MEMBER).unwrap();
    let caps = Caps {
        page: 1,
        ..Caps::DEFAULT
    };
    let (family, log) = read_within(&main, Some(&fork), caps);
    assert!(!family.is_complete(), "{log}");
    assert!(family.is_ambiguous("b") && !family.is_ambiguous("r"));
}

#[test]
fn a_first_member_page_that_cannot_be_decoded_keeps_the_rows_before_the_bad_one() {
    let main = umcode_db(&[("r", "1", BARE), ("a", "1", BARE), ("b", "1", BARE)]);
    let schema = Schema::load(&main).unwrap();
    let conn = fork_db("");
    member(&conn, "a", "r", "r", None);
    member(&conn, "b", "r", "r", None);
    conn.execute_batch(BAD_MEMBER).unwrap();
    let reader = Reader::new(&main);
    let beside = Reader::beside(&conn, &reader);
    let shape = ForkShape {
        member_links: true,
        ..ForkShape::default()
    };
    let fork = Fork {
        reader: &beside,
        shape,
    };
    let family = Family::read(&reader, &schema, Some(&fork));
    assert!(family.is_complete() && beside.failed_any());
    assert_eq!(family.owner_of("a"), Some("r"));
    for id in ["r", "b"] {
        assert!(!family.is_child(id) && !family.is_ambiguous(id), "{id}");
    }
}

#[test]
fn a_fork_without_usable_member_rows_is_marked_and_an_absent_one_is_not() {
    let old_shape = "DROP TABLE fork_orch_members;
        CREATE TABLE fork_orch_members (thread_id TEXT PRIMARY KEY, role_slug TEXT, reservation_id TEXT);";
    for (damage, marked) in [
        (None, false),
        (Some(""), false),
        (Some(old_shape), true),
        (Some(BAD_MEMBER), true),
    ] {
        let (state, source) = (TempDir::new("family-state"), TempDir::new("family-src"));
        let root = std::fs::canonicalize(&source.0).unwrap();
        let main = Connection::open(root.join(T3_DB)).unwrap();
        main.execute_batch(UMCODE_MAIN_SQL).unwrap();
        add_threads(&main, &[("r", "1", &top("r"))]);
        message(&main, "r");
        drop(main);
        if let Some(damage) = damage {
            std::fs::create_dir(root.join("fork")).unwrap();
            let fork = Connection::open(root.join("fork/orchestration.sqlite")).unwrap();
            fork.execute_batch(UMCODE_FORK_SQL).unwrap();
            member(&fork, "b", "r", "r", None);
            fork.execute_batch(damage).unwrap();
        }
        let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
        let plan = scanned.migration.unwrap();
        assert_eq!(plan.threads.len(), 1, "{damage:?}");
        let markers: Vec<_> = plan
            .markers
            .iter()
            .map(|m| m.source_path.as_str())
            .collect();
        let expected: &[&str] = if marked { &["notice:umcode_fork"] } else { &[] };
        assert_eq!(markers, expected, "{damage:?}");
    }
}

#[test]
fn without_a_readable_member_table_the_main_database_decides_alone() {
    let main = named_tops();
    assert_eq!(tree(&read(&main, None), "r"), [("a", "r"), ("x", "a")]);

    let schema = Schema::load(&main).unwrap();
    let old = Connection::open_in_memory().unwrap();
    let (family, log) = logged(|| {
        let reader = Reader::new(&main);
        let beside = Reader::beside(&old, &reader);
        let fork = Fork {
            reader: &beside,
            shape: ForkShape::default(),
        };
        let family = Family::read(&reader, &schema, Some(&fork));
        assert!(beside.failed_any(), "this sets the fork marker");
        family
    });
    assert!(family.is_complete() && !family.is_ambiguous("r"));
    assert!(log.contains("umcode_member_links_missing"), "{log}");
}

#[test]
fn a_refused_message_lookup_leaves_the_named_thread_ambiguous() {
    let main = umcode_db(&[("r", "1", &top("r"))]);
    sub(&main, "s", "r", "named", Some("1"));
    main.execute_batch(
        "DROP INDEX orchestration_v2_projection_messages_thread_created_idx;
         DROP INDEX orchestration_v2_projection_messages_latest_user_idx;",
    )
    .unwrap();
    let (family, log) = read_within(&main, None, Caps::DEFAULT);
    assert!(family.is_ambiguous("named") && !family.is_child("named"));
    assert!(!family.is_ambiguous("r") && !family.is_complete());
    assert!(log.contains("umcode_query_refused"), "{log}");
}

#[test]
fn rows_with_over_long_ids_are_passed_and_the_children_they_name_still_count() {
    let main = umcode_db(&[
        ("r", "1", &top("r")),
        ("a", "1", BARE),
        ("b", "1", BARE),
        ("c", "1", BARE),
        ("d", "1", BARE),
    ]);
    let long = |start: &str| format!("{start}{}", "x".repeat(MAX_ID_BYTES));
    sub(&main, "1", "r", "a", Some("1"));
    sub(&main, &long("2"), "r", "b", Some("1"));
    sub(&main, &long("3"), "r", "c", Some("1"));
    sub(&main, "4", "r", &long("child"), Some("1"));
    sub(&main, "5", &long("parent"), "d", Some("1"));
    for page in [1, 2, 1_000] {
        let caps = Caps {
            page,
            ..Caps::DEFAULT
        };
        let (family, log) = read_within(&main, None, caps);
        assert!(family.is_complete(), "{log}");
        assert_eq!(tree(&family, "r"), [("a", "r"), ("b", "r"), ("c", "r")]);
        assert!(family.is_child("d") && family.owner_of("d").is_none());
        let warned = "reason=\"umcode_id_too_long\" query=\"family_subagents\" count=4";
        assert!(log.contains(warned), "{page}: {log}");
    }
}
