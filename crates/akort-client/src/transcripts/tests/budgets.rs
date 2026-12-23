//! What one change costs, counted; the numbers must not grow with the history.

use std::sync::Arc;

use super::support::{row, rows, text};
use crate::transcripts::counters::{Counters, measure};
use crate::transcripts::{ThreadSummaries, ThreadSummary, ThreadWindow, Transcripts};

/// Four full trie levels: enough for a million ids. The cost below it grows with the logarithm of their number.
const MAX_TRIE_ENTRIES: usize = 128;

fn worst(a: Counters, b: Counters) -> Counters {
    Counters {
        row_pointers_cloned: a.row_pointers_cloned.max(b.row_pointers_cloned),
        rows_visited: a.rows_visited.max(b.rows_visited),
        bodies_cloned: a.bodies_cloned.max(b.bodies_cloned),
        trie_entries_cloned: a.trie_entries_cloned.max(b.trie_entries_cloned),
        spine_pointers_cloned: a.spine_pointers_cloned.max(b.spine_pointers_cloned),
    }
}

fn history(threads: u64, rows_each: u64) -> Arc<Transcripts> {
    let items = (0..threads).flat_map(|thread| {
        (0..rows_each).map(move |ordinal| {
            let item = text(&format!("thread-{thread}"), ordinal, "text");
            (format!("item-{thread}-{ordinal}"), item)
        })
    });
    Arc::new(items.collect())
}

/// Runs one change on a copy of a shared snapshot and checks that only its thread was touched.
fn change(
    snapshot: &mut Arc<Transcripts>,
    thread_id: &str,
    change: impl FnOnce(&mut Transcripts),
) -> Counters {
    let before = Arc::clone(snapshot);
    let ((), cost) = measure(|| change(Arc::make_mut(snapshot)));
    for (id, window) in snapshot.threads() {
        let same = before
            .thread(id)
            .is_some_and(|old| Arc::ptr_eq(old, window));
        assert_eq!(same, id != thread_id, "{id}");
    }
    let (diff, compared) = measure(|| {
        let window = snapshot.thread(thread_id).expect("resident");
        window.diff(before.thread(thread_id).expect("resident"))
    });
    assert_ne!(diff, crate::transcripts::WindowDiff::Reset);
    assert!(compared.rows_visited <= 64, "{compared:?}");
    cost
}

#[test]
fn one_delta_costs_the_same_at_any_history_length() {
    for (threads, rows_each) in [(100, 10), (100, 1000), (1, 1000), (1, 100_000)] {
        let mut snapshot = history(threads, rows_each);
        let thread_id = "thread-0";
        let (mut append, mut edit, mut guard) = Default::default();
        // Enough appends to pass a chunk boundary twice, each on a snapshot someone else holds.
        for n in 0..130 {
            let ordinal = rows_each + n;
            let cost = change(&mut snapshot, thread_id, |map| {
                map.insert(format!("new-{n}"), text(thread_id, ordinal, "new"));
            });
            append = worst(append, cost);
            let old = n * (rows_each / 130).max(1) % rows_each;
            let cost = change(&mut snapshot, thread_id, |map| {
                map.insert(
                    format!("item-0-{old}"),
                    text(thread_id, old, &format!("edit {n}")),
                );
            });
            edit = worst(edit, cost);
            let cost = change(&mut snapshot, thread_id, |map| {
                map.get_mut(&format!("item-0-{old}"))
                    .expect("held")
                    .occurred_at = Some(prost_types::Timestamp {
                    seconds: n as i64,
                    nanos: 1,
                });
            });
            guard = worst(guard, cost);
        }
        let total = threads * rows_each;
        eprintln!(
            "{total} rows, {threads} threads\n  append {append:?}\n  edit {edit:?}\n  get_mut {guard:?}"
        );
        for cost in [append, edit, guard] {
            assert!(cost.row_pointers_cloned <= 64, "{cost:?}");
            assert!(cost.rows_visited <= 64, "{cost:?}");
            assert!(cost.trie_entries_cloned <= MAX_TRIE_ENTRIES, "{cost:?}");
        }
        assert_eq!(append.bodies_cloned, 0);
        assert_eq!(edit.bodies_cloned, 0);
        assert_eq!(
            edit.trie_entries_cloned, 0,
            "an edit leaves the index alone"
        );
        assert_eq!(guard.bodies_cloned, 1, "only the row being changed");
    }
}

#[test]
fn reads_and_pages_do_not_scan_the_window() {
    for count in [1000, 100_000] {
        let base = 1_000_000;
        let old = ThreadWindow::from_rows(rows(base..base + count));
        let last = format!("item-{}", base + count - 1);
        let ((), read) = measure(|| {
            assert_eq!(old.index_of(&last), Some(count as usize - 1));
            assert!(old.row(count as usize / 2).is_some());
            assert!(old.latest_line().is_some() && old.latest_turn_id().is_none());
        });
        assert_eq!(read, Counters::default());

        let mut new = old.clone();
        let page = rows(base - 50..base);
        let ((), cost) = measure(|| new.install(page));
        assert_eq!((cost.row_pointers_cloned, cost.rows_visited), (0, 50));
        let (_, cost) = measure(|| new.trim_front_to(count as usize));
        assert_eq!((cost.row_pointers_cloned, cost.rows_visited), (0, 0));
        let ((), cost) = measure(|| {
            let mut next = old.clone();
            assert_eq!(next.drop_front_chunk(), old.chunks()[0].len());
        });
        assert_eq!((cost.row_pointers_cloned, cost.rows_visited), (0, 0));
    }
}

#[test]
fn one_summary_update_copies_a_bounded_number_of_entries() {
    for threads in [100_u64, 1000, 10_000, 100_000] {
        let mut summaries: ThreadSummaries = (0..threads)
            .map(|n| (format!("thread-{n}"), ThreadSummary::default()))
            .collect();
        let mut most = 0;
        for n in 0..threads {
            let held = summaries.clone();
            let thread_id = format!("thread-{n}");
            let (id, item) = row("item", text(&thread_id, n, "line"));
            let ((), cost) = measure(|| {
                let mut summary = summaries.get(&thread_id).cloned().unwrap_or_default();
                summary.observe(&id, &item);
                summaries.insert(thread_id.clone(), summary);
            });
            assert_eq!(cost.bodies_cloned + cost.row_pointers_cloned, 0);
            most = most.max(cost.trie_entries_cloned);
            let line = |map: &ThreadSummaries| {
                let summary = map.get(&thread_id).expect("known");
                summary.latest_line().map(|line| line.into_owned())
            };
            assert_eq!(
                (line(&held), line(&summaries)),
                (None, Some("line".to_owned()))
            );
        }
        eprintln!("{threads} thread summaries: at most {most} trie entries per update");
        assert!(most <= MAX_TRIE_ENTRIES, "{most}");
        assert!(summaries.remove("thread-0") && !summaries.remove("thread-0"));
        assert_eq!(summaries.len() as u64, threads - 1);
    }
}
