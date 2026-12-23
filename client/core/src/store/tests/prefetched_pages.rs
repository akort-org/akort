//! What a page that nobody waits for may do to rows somebody reads.

use super::helpers::{shadow_store, test_state};
use super::transcript_support::*;
use crate::store::State;
use crate::store::transcript_tail::{TailOrigin, TranscriptTail};
use crate::transcripts::ReadId;
use crate::v1;

/// Installs a prefetched page issued now while the thread is pinned; returns whether it came in.
fn prefetch_pinned(state: &mut State, rows: Vec<v1::TranscriptItem>, has_more: bool) -> bool {
    let store = shadow_store();
    let _pin = store.pin_thread(THREAD);
    let pins = store.inner.pinned_threads.lock();
    let page = v1::PageInfo {
        has_more,
        ..Default::default()
    };
    let tail = TranscriptTail::whole(THREAD, rows, Some(page));
    let generation = state.begin_refresh();
    let origin = TailOrigin::Prefetch {
        is_broken: false,
        pins: &pins,
    };
    state.install_tail(tail, generation, origin)
}

/// Rows 11 to 60 of a thread that may have newer ones.
fn stale() -> State {
    let mut state = test_state();
    install(&mut state, messages(11..=60), true);
    state.view.mark_thread_stale(THREAD);
    state
}

#[test]
fn a_dropped_page_leaves_everything_to_a_load_issued_before_it() {
    let mut state = stale();
    let earlier = state.begin_refresh();
    let before = state.view.clone();
    assert!(!prefetch_pinned(&mut state, messages(251..=300), true));
    assert_eq!(state.view.transcript, before.transcript);
    assert_eq!(state.view.thread_summaries, before.thread_summaries);
    assert!(window(&state).is_stale());
    assert_eq!(token(&state).as_deref(), Some("before-11"));
    install_at(&mut state, messages(261..=300), true, earlier);
    assert_eq!(loaded(&state), (261..=300).collect::<Vec<_>>());
    assert!(!window(&state).is_stale());
}

#[test]
fn a_whole_thread_that_does_not_reach_the_rows_on_screen_is_dropped_too() {
    let mut state = stale();
    assert!(!prefetch_pinned(&mut state, messages(101..=120), false));
    assert_eq!(window(&state).len(), 50);
}

#[test]
fn a_page_of_a_new_epoch_never_replaces_the_rows_on_screen() {
    let mut state = test_state();
    state.table.observe_epoch("one");
    install(&mut state, messages(11..=60), true);
    state.table.observe_epoch("two");
    assert!(!prefetch_pinned(&mut state, messages(11..=60), true));
    assert!(window(&state).is_stale());
    assert_eq!(window(&state).len(), 50);
}

#[test]
fn a_thread_without_rows_takes_any_page() {
    let mut state = test_state();
    assert!(prefetch_pinned(&mut state, messages(1..=50), true));
    assert_eq!(loaded(&state).len(), 50);
}

#[test]
fn a_page_ends_an_older_load_only_when_the_window_starts_elsewhere_after_it() {
    let runs = [
        (11..=70, true, true),
        (11..=70, false, true),
        (31..=80, true, true),
        (5..=70, true, false),
        (15..=70, false, false),
    ];
    for (ordinals, has_more, goes_on) in runs {
        let mut state = stale();
        let load = ReadId::next();
        state.begin_older(THREAD, load).expect("begins");
        let rows = messages(ordinals.clone());
        assert!(prefetch_pinned(&mut state, rows, has_more));
        let is_loading = state.view.is_loading_older(THREAD, load);
        assert_eq!(is_loading, goes_on, "{ordinals:?}, more: {has_more}");
        assert_eq!(window(&state).older().loading, goes_on);
        assert_eq!(loaded(&state).last(), Some(ordinals.end()));
    }
}
