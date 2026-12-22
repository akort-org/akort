//! The newest page of a thread against the window it finds.

use super::helpers::test_state;
use super::transcript_support::*;
use crate::store::State;
use crate::v1::event::Change;

fn generation(state: &State) -> u64 {
    window(state).coverage().generation
}

fn text(state: &State, id: &str) -> String {
    let row = state.view.transcript.get(id).expect("loaded");
    crate::transcripts::transcript_line(row)
        .expect("text")
        .into_owned()
}

#[test]
fn an_overlapping_page_merges_and_leaves_the_older_edge() {
    let mut state = test_state();
    install(&mut state, messages(5..=14), true);
    deliver_rows(&mut state, [15]);
    let before = generation(&state);
    install(&mut state, messages(8..=14), true);
    assert_eq!(loaded(&state), (5..=15).collect::<Vec<_>>());
    assert_eq!(token(&state).as_deref(), Some("before-5"));
    assert_eq!(generation(&state), before);
}

#[test]
fn a_longer_page_moves_the_older_edge() {
    let mut state = test_state();
    install(&mut state, messages(8..=14), true);
    let before = generation(&state);
    install(&mut state, messages(5..=14), true);
    assert_eq!(loaded(&state), (5..=14).collect::<Vec<_>>());
    assert_eq!(token(&state).as_deref(), Some("before-5"));
    assert_ne!(
        generation(&state),
        before,
        "an older page in flight is late"
    );
}

#[test]
fn a_page_past_a_gap_replaces_the_window() {
    let mut state = test_state();
    install(&mut state, messages(1..=10), false);
    let before = generation(&state);
    install(&mut state, messages(50..=60), true);
    assert_eq!(loaded(&state), (50..=60).collect::<Vec<_>>());
    assert_eq!(token(&state).as_deref(), Some("before-50"));
    assert_ne!(generation(&state), before);
}

#[test]
fn a_page_that_touches_the_window_merges() {
    let mut state = test_state();
    install(&mut state, messages(1..=10), false);
    install(&mut state, messages(11..=20), true);
    assert_eq!(loaded(&state), (1..=20).collect::<Vec<_>>());
    assert!(!window(&state).older().has_more);
}

#[test]
fn a_page_confirms_a_live_window() {
    let mut state = test_state();
    deliver_rows(&mut state, [21, 22]);
    install(&mut state, messages(15..=20), true);
    assert_eq!(loaded(&state), (15..=22).collect::<Vec<_>>());
    assert!(!window(&state).is_stale());
    deliver_rows(&mut state, [3]);
    assert_eq!(loaded(&state).first(), Some(&15));
}

#[test]
fn a_row_deleted_during_a_gap_goes_with_the_next_page() {
    let mut state = test_state();
    install(&mut state, messages(1..=10), false);
    deliver_rows(&mut state, [11]);
    install(&mut state, messages([6, 7, 9, 10]), true);
    assert_eq!(loaded(&state), [1, 2, 3, 4, 5, 6, 7, 9, 10, 11]);
    install(&mut state, messages([4, 6, 7, 9, 10, 11]), false);
    assert_eq!(
        loaded(&state),
        [4, 6, 7, 9, 10, 11],
        "nothing is before a page that has no more"
    );
}

#[test]
fn a_page_never_undoes_a_newer_live_edit() {
    let mut state = test_state();
    install(&mut state, messages(1..=5), false);
    deliver(
        &mut state,
        Change::TranscriptItem(message(3, 4, "agent")),
        None,
    );
    install(&mut state, messages(1..=5), false);
    assert_eq!(text(&state, "m-3"), "message 3 v4");
    let mut listed = messages(1..=5);
    listed[2] = message(3, 6, "agent");
    install(&mut state, listed, false);
    assert_eq!(text(&state, "m-3"), "message 3 v6");
}

#[test]
fn a_page_of_an_earlier_load_changes_nothing() {
    let mut state = test_state();
    let early = state.begin_refresh();
    install(&mut state, messages(1..=5), false);
    install_at(&mut state, messages(1..=9), true, early);
    assert_eq!(loaded(&state), [1, 2, 3, 4, 5]);
}

#[test]
fn rows_of_another_thread_are_refused_and_counted() {
    let mut state = test_state();
    let mut rows = messages(1..=3);
    rows[1].thread_id = "other".into();
    install(&mut state, rows, false);
    assert_eq!(loaded(&state), [1, 3]);
    assert_eq!(state.view.rejected_malformed_events, 1);
}

#[test]
fn a_new_epoch_outdates_a_confirmed_window() {
    let mut state = test_state();
    state.table.observe_epoch("one");
    install(&mut state, messages(5..=9), true);
    let before = generation(&state);
    state.table.observe_epoch("two");
    state.sync_transcript_epoch();
    assert_eq!(loaded(&state), [5, 6, 7, 8, 9], "still shown");
    assert!(window(&state).is_stale() && window(&state).older().has_more);
    assert_eq!(token(&state), None);
    assert_ne!(generation(&state), before);
    install(&mut state, messages(5..=9), true);
    assert!(!window(&state).is_stale());
    assert_eq!(token(&state).as_deref(), Some("before-5"));
}

#[cfg(feature = "test-support")]
#[test]
fn fixtures_can_set_what_only_a_host_answers() {
    let mut view = crate::StoreSnapshot::default();
    let older = crate::OlderState {
        has_more: true,
        error: Some("offline".into()),
        ..Default::default()
    };
    view.set_thread_older(THREAD, older.clone());
    view.set_thread_stale(THREAD, true);
    let window = view.transcript.thread(THREAD).expect("resident");
    assert!(window.is_stale() && window.older() == &older);
    assert!(view.threads_with_older.contains(THREAD));
    view.set_thread_older(THREAD, crate::OlderState::default());
    assert!(view.threads_with_older.is_empty());
}
