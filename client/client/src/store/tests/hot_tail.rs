//! The limits of unpinned windows, one by one and together.

use std::sync::Arc;

use super::helpers::{reference, shadow_store, test_state};
use super::transcript_support::deliver;
use crate::store::State;
use crate::store::hot_tail::PinnedThreads;
use crate::store::transcript_tail::TranscriptTail;
use crate::sync::{Collection, InterestSpec};
use crate::transcripts::{Counters, ReadId, measure};
use crate::v1::event::Change;
use crate::v1::transcript_item::Body;
use crate::{ThreadWindow, v1};

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;

/// A message whose protobuf takes a little more than `size` bytes.
fn message(thread_id: &str, ordinal: u64, size: usize) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: reference("transcript", &format!("{thread_id}-{ordinal}"), 1),
        thread_id: thread_id.into(),
        ordinal,
        body: Some(Body::Text(v1::TextSegment {
            text: "x".repeat(size),
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn say(state: &mut State, thread_id: &str, ordinal: u64, size: usize) {
    let item = message(thread_id, ordinal, size);
    deliver(state, Change::TranscriptItem(item), None);
}

fn load(state: &mut State, thread_id: &str, ordinals: std::ops::RangeInclusive<u64>, size: usize) {
    let rows = ordinals.map(|n| message(thread_id, n, size)).collect();
    let generation = state.begin_refresh();
    let tail = TranscriptTail::whole(thread_id, rows, None);
    state.note_transcript_tail(tail, generation);
}

fn settle(state: &mut State) {
    state.settle_tails(&PinnedThreads::default().lock());
}

/// Loads the thread as if somebody had looked at it and left.
fn visit(state: &mut State, thread_id: &str, ordinals: std::ops::RangeInclusive<u64>, size: usize) {
    load(state, thread_id, ordinals, size);
    state.tails.visit(thread_id);
    settle(state);
}

fn window<'a>(state: &'a State, thread_id: &str) -> &'a Arc<ThreadWindow> {
    state.view.transcript.thread(thread_id).expect("resident")
}

fn ordinals(state: &State, thread_id: &str) -> Vec<u64> {
    let rows = window(state, thread_id).rows();
    rows.map(|row| row.ordinal).collect()
}

fn residents(state: &State) -> Vec<String> {
    let threads = state.view.transcript.threads();
    threads.map(|(id, _)| id.to_owned()).collect()
}

fn names(range: std::ops::Range<usize>) -> Vec<String> {
    range.map(|n| format!("t-{n:03}")).collect()
}

/// The books must say what a look at every window says.
fn assert_books(state: &State, pinned: &[&str]) {
    let threads = state.view.transcript.threads();
    let tails: Vec<_> = threads.filter(|(id, _)| !pinned.contains(id)).collect();
    let bytes = tails.iter().map(|(_, window)| window.encoded_bytes()).sum();
    assert_eq!(state.tails.totals(), (tails.len(), bytes));
}

fn interest(thread_id: &str) -> InterestSpec {
    InterestSpec {
        interest_id: "chat".into(),
        collection: Collection::Transcript,
        target: v1::Target {
            thread_id: Some(thread_id.into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 0,
    }
}

#[test]
fn a_tail_that_grows_drops_whole_chunks_and_copies_nothing() {
    let mut state = test_state();
    visit(&mut state, "t", 1..=200, 1);
    let mut trims = 0;
    for ordinal in 201..=900 {
        say(&mut state, "t", ordinal, 1);
        let before = (
            window(&state, "t").len(),
            window(&state, "t").coverage().generation,
        );
        let ((), cost) = measure(|| settle(&mut state));
        let after = window(&state, "t");
        assert!((137..=200).contains(&after.len()), "{}", after.len());
        assert_eq!(
            after.newest_key().map(|(ordinal, _)| ordinal),
            Some(ordinal)
        );
        assert_eq!((cost.row_pointers_cloned, cost.rows_visited), (0, 0));
        let was_trimmed = after.len() < before.0;
        assert_eq!(after.coverage().generation != before.1, was_trimmed);
        if was_trimmed {
            trims += 1;
            assert!(after.older().has_more && after.older().page_token.is_none());
            assert!(state.view.threads_with_older.contains("t"));
        }
    }
    assert!(trims >= 10, "{trims}");
    assert_books(&state, &[]);
}

#[test]
fn a_thread_that_is_left_keeps_exactly_the_newest_200() {
    let mut state = test_state();
    visit(&mut state, "t", 1..=333, 1);
    assert_eq!(ordinals(&state, "t"), (134..=333).collect::<Vec<_>>());
}

#[test]
fn a_heavy_tail_loses_chunks_then_rows_but_never_its_newest_row() {
    let mut state = test_state();
    visit(&mut state, "chunks", 1..=100, 8 * KIB);
    let kept = window(&state, "chunks");
    assert_eq!(ordinals(&state, "chunks"), (51..=100).collect::<Vec<_>>());
    assert!(kept.encoded_bytes() <= 512 * KIB && kept.older().has_more);

    visit(&mut state, "rows", 1..=10, 100 * KIB);
    assert_eq!(ordinals(&state, "rows"), [6, 7, 8, 9, 10]);

    visit(&mut state, "giant", 1..=3, 600 * KIB);
    assert_eq!(ordinals(&state, "giant"), [3]);
    say(&mut state, "giant", 4, 700 * KIB);
    settle(&mut state);
    assert_eq!(ordinals(&state, "giant"), [4]);
    assert_books(&state, &[]);
}

#[test]
fn the_least_recently_visited_of_65_threads_goes() {
    let mut state = test_state();
    for thread_id in names(0..64) {
        visit(&mut state, &thread_id, 1..=2, 1);
    }
    say(&mut state, "t-001", 3, 1);
    state.tails.visit("t-000");
    settle(&mut state);
    assert_eq!(residents(&state).len(), 64);
    visit(&mut state, "t-064", 1..=2, 1);
    assert!(
        !residents(&state).contains(&"t-001".into()),
        "a live row is no visit"
    );
    assert_eq!(residents(&state).len(), 64);
    let summary = state.view.thread_summaries.get("t-001").expect("known");
    assert_eq!(summary.newest(), Some((3, "t-001-3")));
    visit(&mut state, "t-065", 1..=2, 1);
    assert!(!residents(&state).contains(&"t-002".into()));
    assert!(residents(&state).contains(&"t-000".into()));
    assert_books(&state, &[]);
}

#[test]
fn threads_nobody_visited_go_before_visited_ones() {
    let mut state = test_state();
    for thread_id in names(0..62) {
        visit(&mut state, &thread_id, 1..=2, 1);
    }
    load(&mut state, "prefetched", 1..=2, 1);
    settle(&mut state);
    say(&mut state, "overheard", 9, 1);
    settle(&mut state);
    visit(&mut state, "new-1", 1..=2, 1);
    assert!(state.view.transcript.thread("overheard").is_none());
    assert!(!state.view.threads_with_older.contains("overheard"));
    visit(&mut state, "new-2", 1..=2, 1);
    assert!(state.view.transcript.thread("prefetched").is_none());
    assert_eq!(residents(&state).len(), 64);
    say(&mut state, "overheard", 10, 1);
    settle(&mut state);
    assert!(state.view.transcript.thread("overheard").is_none());
    let summary = state.view.thread_summaries.get("overheard").expect("known");
    assert_eq!(summary.newest(), Some((10, "overheard-10")));
    assert_books(&state, &[]);
}

#[test]
fn all_tails_together_stay_below_16_mib() {
    let mut state = test_state();
    for thread_id in names(0..40) {
        visit(&mut state, &thread_id, 1..=4, 125 * KIB);
        assert!(state.tails.totals().1 <= 16 * MIB);
    }
    let kept = residents(&state);
    assert_eq!(kept, names(40 - kept.len()..40), "the last visited ones");
    assert_eq!(kept.len(), 32);
    for ordinal in 5..=8 {
        say(&mut state, "t-020", ordinal, 125 * KIB);
        settle(&mut state);
    }
    assert_eq!(
        ordinals(&state, "t-020").len(),
        4,
        "its own limit holds too"
    );
    assert_books(&state, &[]);
}

#[test]
fn pinned_threads_are_beyond_every_bound() {
    let mut state = test_state();
    let store = shadow_store();
    let pins = &store.inner.pinned_threads;
    state.table.subscribe(interest("shown"));
    let (first, second) = (store.pin_thread("pinned"), store.pin_thread("pinned"));
    load(&mut state, "shown", 1..=500, 40 * KIB);
    load(&mut state, "pinned", 1..=500, 40 * KIB);
    state.settle_tails(&pins.lock());
    for thread_id in names(0..70) {
        load(&mut state, &thread_id, 1..=3, 200 * KIB);
        state.tails.visit(&thread_id);
        state.settle_tails(&pins.lock());
    }
    for thread_id in ["shown", "pinned"] {
        assert_eq!(window(&state, thread_id).len(), 500);
        assert!(!window(&state, thread_id).older().has_more);
    }
    assert!(state.tails.totals().1 <= 16 * MIB);
    assert_books(&state, &["shown", "pinned"]);

    drop(first);
    state.tails.visit("pinned");
    state.settle_tails(&pins.lock());
    assert_eq!(window(&state, "pinned").len(), 500, "one pin is left");
    drop(second);
    state.tails.visit("pinned");
    state.table.close("chat");
    state.leave_thread("shown");
    state.settle_tails(&pins.lock());
    for thread_id in ["shown", "pinned"] {
        assert!(window(&state, thread_id).encoded_bytes() <= 512 * KIB);
    }
    assert_books(&state, &[]);
}

#[test]
fn a_thread_pinned_since_it_was_counted_costs_no_other_its_place() {
    let mut state = test_state();
    let store = shadow_store();
    let pins = &store.inner.pinned_threads;
    for thread_id in names(0..64) {
        visit(&mut state, &thread_id, 1..=2, 1);
    }
    let _pin = store.pin_thread("t-063");
    load(&mut state, "t-064", 1..=2, 1);
    state.tails.visit("t-064");
    state.settle_tails(&pins.lock());
    assert_eq!(residents(&state), names(0..65));
    assert_books(&state, &["t-063"]);
}

/// The published snapshot shares everything, so what a delta changes is copied.
#[test]
fn a_background_delta_costs_the_same_beside_2_and_64_full_tails() {
    let costs = [2, 64].map(|count| {
        let mut state = test_state();
        for thread_id in names(0..count) {
            visit(&mut state, &thread_id, 1..=190, 100);
        }
        let published = state.view.clone();
        let item = message("t-001", 191, 100);
        let ((), cost) = measure(|| {
            deliver(&mut state, Change::TranscriptItem(item), None);
            settle(&mut state);
        });
        for (thread_id, before) in published.transcript.threads() {
            let is_same = Arc::ptr_eq(before, window(&state, thread_id));
            assert_eq!(is_same, thread_id != "t-001", "{thread_id}");
        }
        assert_eq!(state.view.transcript.threads().len(), count);
        eprintln!("{count} tails: {cost:?}");
        cost
    });
    let [few, many] = costs;
    assert_eq!(
        many.spine_pointers_cloned - few.spine_pointers_cloned,
        62,
        "one pointer per window in the map itself"
    );
    let rows_only = |cost: Counters| Counters {
        spine_pointers_cloned: 0,
        trie_entries_cloned: 0,
        ..cost
    };
    assert_eq!(rows_only(few), rows_only(many));
    assert!(many.rows_visited <= 64 && many.row_pointers_cloned <= 64);
    assert_eq!(many.bodies_cloned, 0);
    assert!(many.trie_entries_cloned <= 128, "{many:?}");
}

#[test]
fn a_page_brings_back_live_rows_that_were_evicted_while_it_was_in_flight() {
    let mut state = test_state();
    let read = ReadId::next();
    state.page_reads.begin("t", read);
    say(&mut state, "t", 101, 1);
    say(&mut state, "t", 103, 1);
    for thread_id in names(0..64) {
        visit(&mut state, &thread_id, 1..=2, 1);
    }
    assert!(state.view.transcript.thread("t").is_none(), "evicted");
    load(&mut state, "t", 51..=100, 1);
    state.page_reads.end("t", read);
    let mut expected: Vec<u64> = (51..=101).collect();
    expected.push(103);
    assert_eq!(
        ordinals(&state, "t"),
        expected,
        "102 was deleted, not missed"
    );
    assert!(!window(&state, "t").is_stale());
}
