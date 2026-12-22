//! What is known of a thread beside its window.

use super::helpers::test_state;
use super::transcript_support::*;
use crate::store::State;
use crate::v1::event::Change;

fn latest(state: &State) -> (Option<String>, Option<String>, Option<i64>) {
    let summary = state.view.thread_summaries.get(THREAD).expect("known");
    (
        summary.latest_line().map(|line| line.into_owned()),
        summary.latest_turn_id().map(str::to_owned),
        summary.latest_at().map(|at| at.seconds),
    )
}

fn facts(ordinal: u64, revision: u64) -> (Option<String>, Option<String>, Option<i64>) {
    (
        Some(format!("message {ordinal} v{revision}")),
        Some(format!("turn-{ordinal}")),
        Some(1_000 + ordinal as i64),
    )
}

#[test]
fn a_summary_follows_new_rows_edits_and_pages() {
    let mut state = test_state();
    deliver_rows(&mut state, [1, 2]);
    assert_eq!(latest(&state), facts(2, 1));
    deliver(
        &mut state,
        Change::TranscriptItem(message(2, 3, "agent")),
        None,
    );
    assert_eq!(latest(&state), facts(2, 3));
    install(&mut state, messages(40..=45), true);
    assert_eq!(latest(&state), facts(45, 1));
}

#[test]
fn deleting_the_newest_row_brings_back_the_one_before() {
    let mut state = test_state();
    install(&mut state, messages(1..=3), false);
    delete(&mut state, 3);
    assert_eq!(latest(&state), facts(2, 1));
    assert_eq!(loaded(&state), [1, 2]);
}

#[test]
fn a_line_from_before_the_window_is_kept_and_follows_its_edits() {
    let mut state = test_state();
    install(&mut state, messages(1..=3), false);
    let mut silent = messages(10..=12);
    for row in &mut silent {
        row.body = None;
    }
    install(&mut state, silent, true);
    let line = |state: &State| latest(state).0;
    assert_eq!(line(&state).as_deref(), Some("message 3 v1"));
    let edit = |revision| Change::TranscriptItem(message(3, revision, "agent"));
    deliver(&mut state, edit(5), None);
    deliver(&mut state, edit(4), None);
    assert_eq!(line(&state).as_deref(), Some("message 3 v5"));
    assert_eq!(loaded(&state), [10, 11, 12]);
}
