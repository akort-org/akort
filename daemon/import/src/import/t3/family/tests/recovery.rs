// SPDX-License-Identifier: AGPL-3.0-only
//! What lookups by id make up for, and that the work stays in proportion to the rows.

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashMap;

use super::super::evidence::{SubLink, latest_first};
use super::*;
use crate::import::t3::assemble::Source;
use crate::import::t3::tests::read_bounds::traced;
use crate::import::t3::threads::read_candidates;

const ONE_ROW: Caps = Caps {
    subs: 1,
    ..Caps::DEFAULT
};

/// The ids that the thread lists take with a family index read within `caps`.
fn listed(main: &Connection, caps: Caps) -> (Vec<String>, Family) {
    let schema = Schema::load(main).unwrap();
    let reader = Reader::new(main);
    let family = Family::read_within(&reader, &schema, None, caps);
    let cx = Source {
        main: &reader,
        schema: &schema,
        fork: None,
        family: &family,
    };
    let found = read_candidates(&cx, &HashMap::new()).unwrap().threads;
    let ids = found.into_iter().map(|c| c.thread.thread_id).collect();
    (ids, family)
}

#[test]
fn threads_known_only_from_messages_are_proven_after_a_capped_read() {
    let main = Connection::open_in_memory().unwrap();
    main.execute_batch(
        "CREATE TABLE projection_thread_messages (message_id INTEGER PRIMARY KEY, thread_id TEXT, role TEXT);
         CREATE INDEX by_thread ON projection_thread_messages(thread_id);
         CREATE TABLE orchestration_v2_projection_subagents
           (subagent_id TEXT PRIMARY KEY, thread_id TEXT, child_thread_id TEXT);
         CREATE INDEX by_child ON orchestration_v2_projection_subagents(child_thread_id);
         INSERT INTO projection_thread_messages (thread_id, role)
           VALUES ('root', 'user'), ('other', 'user'), ('kid', 'user'), ('late', 'user');
         INSERT INTO orchestration_v2_projection_subagents VALUES ('1', 'root', 'kid'), ('2', 'root', 'late');",
    )
    .unwrap();
    let (ids, family) = listed(&main, ONE_ROW);
    assert_eq!(ids, ["other", "root"]);
    assert_eq!(tree(&family, "root"), [("kid", "root"), ("late", "root")]);
    assert!(!family.is_complete());
}

#[test]
fn a_thread_beyond_the_row_cap_that_ranks_early_is_listed() {
    let caps = Caps {
        threads: 1,
        ..Caps::DEFAULT
    };
    let main = umcode_db(&[
        ("early", "9", BARE),
        (
            "child",
            "8",
            &lineage("early", Some("early"), "subagent", ""),
        ),
        ("late", "1", BARE),
    ]);
    let (ids, family) = listed(&main, caps);
    assert_eq!(ids, ["early", "late"]);
    assert_eq!(tree(&family, "early"), [("child", "early")]);

    let main = umcode_db(&[]);
    for id in ["a", "b", "thread:delegated-task:c"] {
        v1(&main, id);
    }
    assert_eq!(listed(&main, caps).0, ["a", "b"]);
}

#[test]
fn a_child_without_a_usable_parent_is_looked_up_beyond_the_cap() {
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("broken", "1", &lineage("", Some("gone"), "subagent", "")),
        ("x", "1", &lineage("", Some("y"), "subagent", "")),
        ("y", "1", &lineage("", Some("x"), "subagent", "")),
        (DELEGATED, "1", BARE),
        ("below", "1", &lineage("", Some(DELEGATED), "subagent", "")),
    ]);
    sub(&main, "0", "r", "nowhere", Some("1"));
    for (id, child) in [("1", "broken"), ("2", "y"), ("3", DELEGATED)] {
        sub(&main, id, "r", child, Some("1"));
    }
    let (family, _) = read_within(&main, None, ONE_ROW);
    assert_eq!(
        tree(&family, "r"),
        [
            ("broken", "r"),
            (DELEGATED, "r"),
            ("y", "r"),
            ("below", DELEGATED),
            ("x", "y"),
        ]
    );
}

#[test]
fn a_stronger_exit_beyond_the_cap_places_the_cycle_as_a_full_read_does() {
    let main = umcode_db(&[
        ("r1", "1", BARE),
        ("r2", "1", BARE),
        ("a", "1", &lineage("r1", Some("b"), "subagent", "")),
        ("b", "1", &lineage("", Some("a"), "subagent", "")),
    ]);
    let fork = fork_db("");
    member(&fork, "0", "r1", "r1", None);
    member(&fork, "b", "r2", "r2", None);
    let capped = Caps {
        members: 1,
        ..Caps::DEFAULT
    };
    for caps in [Caps::DEFAULT, capped] {
        let (family, _) = read_within(&main, Some(&fork), caps);
        assert_eq!(tree(&family, "r2"), [("b", "r2"), ("a", "b")]);
        assert!(!family.is_ambiguous("a") && !family.is_ambiguous("b"));
    }
}

#[test]
fn a_rescue_that_an_unseen_thread_could_change_is_ambiguous() {
    let main = umcode_db(&[
        ("r1", "1", BARE),
        ("r2", "1", BARE),
        (DELEGATED, "1", BARE),
        ("a", "1", &lineage("", Some(DELEGATED), "subagent", "")),
        ("kid", "1", &lineage("r1", Some(DELEGATED), "subagent", "")),
    ]);
    let fork = fork_db("");
    member(&fork, "0", "r1", "r1", None);
    member(&fork, "a", " ", "r2", None);
    let family = read(&main, Some(&fork));
    assert_eq!(family.owner_of("kid"), Some("r2"), "`a` comes first");

    let caps = Caps {
        members: 1,
        ..Caps::DEFAULT
    };
    let (family, _) = read_within(&main, Some(&fork), caps);
    for id in [DELEGATED, "a", "kid"] {
        assert!(family.is_child(id) && family.is_ambiguous(id), "{id}");
    }
    assert!(tree(&family, "r1").is_empty() && tree(&family, "r2").is_empty());
    let log = unplaced(&family, &["r1", "r2"]);
    assert!(
        log.contains("reason=\"umcode_child_ambiguous\" count=3"),
        "{log}"
    );
}

#[test]
fn an_archived_top_that_a_later_row_names_is_looked_up_for_its_children() {
    let main = umcode_db(&[
        ("r", "1", BARE),
        ("dead", "1", BARE),
        ("c", "1", &lineage("", Some("dead"), "subagent", "")),
    ]);
    main.execute_batch(
        "UPDATE orchestration_v2_projection_threads SET archived_at = '1' WHERE thread_id = 'dead';",
    )
    .unwrap();
    sub(&main, "1", "r", "nowhere", Some("1"));
    sub(&main, "2", "r", "dead", Some("1"));
    let (family, _) = read_within(&main, None, ONE_ROW);
    assert_eq!(tree(&family, "r"), [("dead", "r"), ("c", "dead")]);
}

#[test]
fn a_lookup_that_leaves_rows_unread_says_so() {
    for (newer, cut) in [(15, false), (17, true)] {
        let main = umcode_db(&[("r", "1", BARE), ("c", "1", BARE)]);
        sub(&main, "a", "r", "nowhere", Some("1"));
        sub(&main, "b", "r", "c", Some("1"));
        for row in 0..newer {
            sub(&main, &format!("n{row}"), "gone", "c", Some("2"));
        }
        let (family, log) = read_within(&main, None, ONE_ROW);
        assert!(family.is_child("c"));
        assert_eq!(family.owner_of("c"), (!cut).then_some("r"));
        let told = "reason=\"umcode_family_links_cut\" query=\"family_child_subagents\" count=1";
        assert_eq!(log.contains(told), cut, "{log}");
    }
}

/// Counts how often it is compared.
struct Counted<'c>(usize, &'c Cell<usize>);

impl Ord for Counted<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.1.set(self.1.get() + 1);
        self.0.cmp(&other.0)
    }
}

impl PartialOrd for Counted<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Eq for Counted<'_> {}

impl PartialEq for Counted<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

#[test]
fn links_of_one_child_are_appended_and_sorted_once() {
    const ROWS: usize = 200_000;
    let mut evidence = Evidence::default();
    for row in 0..ROWS {
        let link = SubLink {
            started: format!("{row:06}"),
            id: String::new(),
            parent: None,
        };
        evidence.add_sub("c".to_owned(), link);
    }
    let ends = |evidence: &Evidence| {
        let links = &evidence.subs["c"];
        [&links[0], &links[ROWS - 1]].map(|link| link.started.clone())
    };
    assert_eq!(ends(&evidence), ["000000", "199999"], "nothing was shifted");
    evidence.sort_subs();
    assert_eq!(ends(&evidence), ["199999", "000000"]);

    let compared = Cell::new(0);
    // A fixed odd factor scatters the values; every one comes twice.
    let mut links: Vec<_> = (0..ROWS)
        .map(|row| Counted(row * 7_919 % (ROWS / 2), &compared))
        .collect();
    latest_first(&mut links);
    assert_eq!(links.len(), ROWS / 2);
    assert!(links.first().is_some_and(|link| link.0 == ROWS / 2 - 1));
    let bound = ROWS * 40;
    assert!(compared.get() < bound, "{} over {bound}", compared.get());
}

#[test]
fn pages_of_over_long_keys_cost_steps_in_proportion_to_the_rows() {
    let steps = [2_000, 8_000].map(|rows| {
        let mut main = umcode_db(&[("r", "1", BARE), ("c", "1", BARE)]);
        main.execute_batch(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows})
             INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
               provider, child_thread_id, origin, status, started_at, updated_at, payload_json)
             SELECT printf('%.600c%06d', 'x', i), 'r', 'n', 'claude', 'c', 'app', 'completed', '1', '1', '{{}}' FROM n;"
        ))
        .unwrap();
        let caps = Caps {
            page: 100,
            ..Caps::DEFAULT
        };
        let ((family, _), runs) = traced(&mut main, |main| read_within(main, None, caps));
        assert_eq!(tree(&family, "r"), [("c", "r")]);
        let pages = runs.iter().filter(|run| {
            run.sql.contains("ORDER BY subagent_id") && !run.sql.starts_with("EXPLAIN")
        });
        pages.map(|run| i64::from(run.steps)).sum::<i64>()
    });
    assert!(steps[0] > 0 && steps[1] <= 5 * steps[0], "{steps:?}");
}
