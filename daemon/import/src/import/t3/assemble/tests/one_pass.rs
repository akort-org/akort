// SPDX-License-Identifier: AGPL-3.0-only
//! The commit read, which lists and loads in one pass over both databases.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::path::PathBuf;

use super::end_to_end::full;
use super::logged;
use super::support::*;
use crate::import::snapshots::LoadedThreadTurns;
use crate::import::source::Scan;
#[cfg(unix)]
use crate::import::source::hooks::{on_before_open, opened_paths};
#[cfg(unix)]
use crate::import::t3::read_source;

fn paths(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| format!("thread:{id}")).collect()
}

/// The commit read, after a check that it lists what the preview lists.
fn read_like_a_preview(
    source: &Umcode,
    ids: &[&str],
) -> (Scan, BTreeMap<String, LoadedThreadTurns>) {
    let (scan, loaded) = source.scan_and_load(&paths(ids)).unwrap();
    let alone = source.scan().unwrap();
    assert_eq!(scan.path, alone.path);
    assert_eq!(scan.fingerprint, alone.fingerprint);
    assert_eq!(scan.items, alone.items);
    assert_eq!(scan.migration, alone.migration);
    assert_eq!(loaded.len(), ids.len());
    (scan, loaded)
}

#[test]
fn one_pass_lists_what_a_scan_lists_and_loads_the_selected_threads() {
    let source = full("one-pass");
    let (scan, loaded) = read_like_a_preview(&source, &["r", "f", "gone"]);
    assert_eq!(scan.migration.unwrap().threads.len(), 2);
    let tree = loaded["thread:r"].tree.as_ref().unwrap();
    assert_eq!((tree.agents.len(), tree.plan_nodes.len()), (3, 4));
    assert_eq!((tree.todos.len(), tree.prs.len()), (2, 2));
    assert_eq!(loaded["thread:gone"], LoadedThreadTurns::default());

    read_like_a_preview(&source, &["f"]);
    read_like_a_preview(&source, &[]);
}

/// Replaces a fork table with a copy that has no index, so lookups in it are refused.
fn unindex(source: &Umcode, table: &str) {
    source
        .fork
        .execute_batch(&format!(
            "ALTER TABLE {table} RENAME TO moved; CREATE TABLE {table} AS SELECT * FROM moved;"
        ))
        .unwrap();
}

#[test]
fn an_unread_fork_marks_the_scan_and_every_loaded_thread() {
    let breaks: [fn(&Umcode); 2] = [
        |source| {
            let drop = "ALTER TABLE fork_orch_members RENAME TO moved";
            source.fork.execute_batch(drop).unwrap();
        },
        |source| unindex(source, "fork_orch_todos"),
    ];
    for break_it in breaks {
        let source = full("one-pass-unread");
        break_it(&source);
        let (scan, loaded) = read_like_a_preview(&source, &["r", "f"]);
        assert_eq!(scan.migration.unwrap().markers.len(), 1);
        for turns in loaded.values() {
            assert_eq!(turns.notices.len(), 1);
        }
    }
}

#[test]
fn a_role_lookup_that_fails_in_the_load_leaves_the_digest_alone() {
    let source = full("one-pass-roles");
    // Only the role lookup reads this table; the family index reads the members before the lists.
    unindex(&source, "fork_orch_reservations");
    let (scan, loaded) = read_like_a_preview(&source, &["r"]);
    assert!(scan.migration.unwrap().markers.is_empty());
    assert_eq!(loaded["thread:r"].notices.len(), 1);
}

#[test]
fn a_member_table_without_its_index_leaves_the_marker_and_the_trees_of_the_main_database() {
    let source = full("one-pass-members");
    unindex(&source, "fork_orch_members");
    let ((scan, loaded), log) = logged(|| read_like_a_preview(&source, &["r", "f"]));
    let plan = scan.migration.unwrap();
    assert_eq!(plan.threads.len(), 2);
    let markers: Vec<&str> = plan.markers.iter().map(|m| &*m.source_path).collect();
    assert_eq!(markers, ["notice:umcode_fork"]);
    assert_eq!(tree(&loaded["thread:r"]), ["a<-", "b<a", "subagent:leaf<-"]);
    assert_eq!(tree(&loaded["thread:f"]), ["c<-"]);
    assert!(log.contains("umcode_query_refused"), "{log}");
    assert!(!log.contains("umcode_family_incomplete"), "{log}");
}

#[test]
fn one_pass_reports_the_cuts_of_the_selected_threads_only() {
    let source = Umcode::new("one-pass-cuts");
    for root in ["x", "y"] {
        source.root(root);
        for at in 0..201 {
            source.sub(&format!("{root}{at}"), root, None, "completed");
        }
    }
    let cut = |found: usize, kept: usize| {
        format!("reason=\"umcode_agents_capped\" found={found} kept={kept}")
    };
    let (_, log) = logged(|| source.scan_and_load(&paths(&["x"])).unwrap());
    assert!(log.contains(&cut(201, 200)), "{log}");
    let (_, log) = logged(|| source.scan_and_load(&[]).unwrap());
    assert!(log.contains(&cut(402, 400)), "{log}");
}

#[cfg(unix)]
fn databases(source: &Umcode) -> [PathBuf; 2] {
    ["statev2.sqlite", "fork/orchestration.sqlite"].map(|name| source.root.join(name))
}

#[cfg(unix)]
#[test]
fn one_pass_opens_each_database_as_often_as_one_scan() {
    let source = full("one-pass-opens");
    let paths = paths(&["r", "f"]);
    let opens = |run: &dyn Fn()| {
        let count =
            || databases(&source).map(|db| opened_paths().iter().filter(|p| **p == db).count());
        let before = count();
        run();
        let after = count();
        [after[0] - before[0], after[1] - before[1]]
    };
    let once = opens(&|| drop(source.scan().unwrap()));
    assert!(once.iter().all(|opens| *opens > 0), "{once:?}");
    let twice = opens(&|| {
        source.scan().unwrap();
        source.scan().unwrap();
    });
    assert_eq!(
        twice,
        once.map(|opens| opens * 2),
        "every pass over the databases is counted"
    );
    let both = opens(&|| drop(source.scan_and_load(&paths).unwrap()));
    assert_eq!(both, once);
}

#[cfg(unix)]
#[test]
fn a_main_database_swapped_during_the_pass_is_refused() {
    let (source, other) = (full("one-pass-swap"), full("one-pass-swap-other"));
    let [from, _] = databases(&other);
    let [to, _] = databases(&source);
    // The first open is that of the main database, the second that of its fork.
    on_before_open(move || {
        on_before_open(move || std::fs::rename(&from, &to).unwrap());
    });
    assert!(source.scan_and_load(&paths(&["r"])).is_err());
    assert!(!databases(&other)[0].exists(), "the swap ran");
    source
        .scan_and_load(&paths(&["r"]))
        .expect("the new database is read by a new pass");
}

#[cfg(unix)]
#[test]
fn either_database_swapped_by_the_last_read_is_refused() {
    for at in 0..2 {
        let (source, other) = (full("one-pass-late"), full("one-pass-late-other"));
        let (from, to) = (&databases(&other)[at], &databases(&source)[at]);
        let read = read_source(&source.root, true, &source.state.0, |_, _| {
            std::fs::rename(from, to).unwrap();
            Ok(())
        });
        assert!(read.is_err(), "database {at}");
    }
}
