//! One live row: it joins, is ignored or restarts its thread's window.

use std::sync::Arc;

use super::helpers::test_state;
use super::transcript_support::*;
use crate::v1::event::Change;

#[test]
fn a_live_row_starts_an_unconfirmed_window() {
    let mut state = test_state();
    deliver_rows(&mut state, [7]);
    assert_eq!(loaded(&state), [7]);
    assert!(window(&state).is_stale());
}

#[test]
fn a_gap_restarts_an_unconfirmed_window() {
    let mut state = test_state();
    deliver_rows(&mut state, [5, 6]);
    assert_eq!(loaded(&state), [5, 6]);
    deliver_rows(&mut state, [9]);
    assert_eq!(loaded(&state), [9], "7 and 8 were missed");
    deliver_rows(&mut state, [4]);
    assert_eq!(loaded(&state), [9]);
    deliver_rows(&mut state, [8, 10]);
    assert_eq!(loaded(&state), [8, 9, 10], "rows that touch it join it");
}

#[test]
fn a_confirmed_window_takes_rows_from_its_oldest_on() {
    let mut state = test_state();
    install(&mut state, messages(10..=12), true);
    deliver_rows(&mut state, [13, 15]);
    deliver_rows(&mut state, [9, 3]);
    assert_eq!(loaded(&state), [10, 11, 12, 13, 15]);
    assert!(!window(&state).is_stale());
}

#[test]
fn a_loaded_row_may_move_to_the_end() {
    let mut state = test_state();
    install(&mut state, messages(1..=4), false);
    let mut moved = message(2, 2, "owner");
    moved.ordinal = 5;
    deliver(&mut state, Change::TranscriptItem(moved), None);
    assert_eq!(loaded(&state), [1, 3, 4, 5]);
}

#[test]
fn a_stale_or_unchanged_row_copies_nothing() {
    let mut state = test_state();
    install(&mut state, messages(1..=4), false);
    let edit = Change::TranscriptItem(message(3, 5, "agent"));
    deliver(&mut state, edit.clone(), None);
    let before = state.view.clone();
    deliver(&mut state, edit, None);
    deliver(
        &mut state,
        Change::TranscriptItem(message(3, 4, "agent")),
        None,
    );
    assert!(Arc::ptr_eq(&before.transcript, &state.view.transcript));
    assert!(Arc::ptr_eq(
        &before.thread_summaries,
        &state.view.thread_summaries
    ));
}

#[test]
fn a_row_that_changes_threads_leaves_the_first() {
    let mut state = test_state();
    deliver_rows(&mut state, [1, 2]);
    let mut moved = message(2, 2, "agent");
    moved.thread_id = "other".into();
    deliver(&mut state, Change::TranscriptItem(moved), None);
    assert_eq!(loaded(&state), [1]);
    let other = state.view.transcript.thread("other").expect("resident");
    assert_eq!(other.len(), 1);
}

#[test]
fn deleting_the_only_live_row_forgets_the_thread() {
    let mut state = test_state();
    deliver_rows(&mut state, [4]);
    delete(&mut state, 4);
    assert!(state.view.transcript.thread(THREAD).is_none());
    assert!(!state.view.thread_summaries.contains_key(THREAD));
    deliver_rows(&mut state, [2]);
    assert_eq!(loaded(&state), [2]);
}
