//! What one page of older messages does to the state, step by step and without a host.

use std::sync::Arc;

use super::helpers::{reference, shadow_store, test_state};
use super::transcript_support::*;
use crate::store::State;
use crate::store::history::walk::{Ask, Step, Walk};
use crate::transcripts::{Counters, LoadOlder, ReadId, measure};
use crate::v1::event::Change;
use crate::{ClientError, v1};

fn begin(state: &mut State) -> (ReadId, Ask) {
    let load = ReadId::next();
    let Walk { ask, .. } = state.begin_older(THREAD, load).expect("a load begins");
    (load, ask)
}

fn page(rows: Vec<v1::TranscriptItem>, has_more: bool) -> v1::ListTranscriptResponse {
    let first = rows.iter().map(|row| row.ordinal).min().unwrap_or(0);
    v1::ListTranscriptResponse {
        rows,
        page: Some(v1::PageInfo {
            has_more,
            next_page_token: if has_more {
                format!("before-{first}")
            } else {
                String::new()
            },
            total_count_hint: None,
        }),
        ..Default::default()
    }
}

fn install_older(
    state: &mut State,
    (load, ask): (ReadId, Ask),
    rows: Vec<v1::TranscriptItem>,
    has_more: bool,
) -> LoadOlder {
    match state.install_older(THREAD, load, page(rows, has_more), &ask) {
        Ok(Step::Done(outcome)) => outcome,
        Ok(Step::Next(next)) => panic!("one page is enough, not {next:?}"),
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn a_page_installs_the_same_window_in_any_order() {
    let windows = [false, true].map(|is_descending| {
        let ordered = |mut rows: Vec<v1::TranscriptItem>| {
            if is_descending {
                rows.reverse();
            }
            rows
        };
        let mut state = test_state();
        install(&mut state, ordered(messages(101..=150)), true);
        let load = begin(&mut state);
        let outcome = install_older(&mut state, load, ordered(messages(51..=100)), true);
        assert_eq!(outcome, LoadOlder::Loaded { rows: 50 });
        install(&mut state, ordered(messages(121..=170)), true);
        assert_eq!(loaded(&state), (51..=170).collect::<Vec<_>>());
        assert_eq!(token(&state).as_deref(), Some("before-51"));
        assert!(window(&state).older().has_more);
        Arc::clone(window(&state))
    });
    assert_eq!(windows[0], windows[1]);
}

#[test]
fn a_trimmed_window_is_walked_from_the_newest_message() {
    let mut state = test_state();
    install(&mut state, messages(101..=400), true);
    let load = begin(&mut state);
    let before = window(&state).coverage().generation;
    assert_eq!(state.trim_thread(&Default::default(), THREAD, 200), 100);
    assert_ne!(window(&state).coverage().generation, before);
    let older = window(&state).older();
    assert!(older.has_more && !older.loading && older.page_token.is_none());
    assert_eq!(
        install_older(&mut state, load, messages(51..=100), true),
        LoadOlder::Superseded,
        "race 2: the page was asked for before the trim"
    );
    assert_eq!(loaded(&state), (201..=400).collect::<Vec<_>>());

    install(&mut state, messages(351..=400), true);
    assert_eq!(
        token(&state),
        None,
        "that page does not reach the oldest row"
    );
    let load = begin(&mut state);
    assert!(load.1.token.is_none());
    assert_eq!(load.1.rows, 250);
    let outcome = install_older(&mut state, load, messages(151..=400), true);
    assert_eq!(outcome, LoadOlder::Loaded { rows: 50 });
    assert_eq!(loaded(&state), (151..=400).collect::<Vec<_>>());
    assert_eq!(token(&state).as_deref(), Some("before-151"));
}

#[test]
fn a_trim_keeps_every_row_of_a_pinned_thread() {
    let mut state = test_state();
    install(&mut state, messages(1..=300), false);
    let store = shadow_store();
    let pins = &store.inner.pinned_threads;
    let mut trim = || state.trim_thread(&pins.lock(), THREAD, 200);
    let (first, second) = (store.pin_thread(THREAD), store.pin_thread(THREAD));
    drop(first);
    assert_eq!(trim(), 0, "still shown once");
    drop(second);
    assert_eq!(trim(), 100);
}

#[test]
fn changes_are_kept_only_while_a_page_is_in_flight() {
    let mut state = test_state();
    install(&mut state, messages(101..=150), true);
    delete(&mut state, 60);
    assert!(state.page_reads.changes(THREAD).is_none());
    let load = begin(&mut state);
    let newest = ReadId::next();
    state.page_reads.begin(THREAD, newest);
    delete(&mut state, 61);
    deliver_rows(&mut state, [62]);
    assert_eq!(state.page_reads.changes(THREAD).map(|c| c.len()), Some(2));
    install_older(&mut state, load, messages(51..=100), true);
    assert!(!loaded(&state).contains(&61));
    assert!(state.page_reads.changes(THREAD).is_some(), "one is left");
    state.page_reads.end(THREAD, newest);
    state.page_reads.end(THREAD, newest);
    assert!(state.page_reads.changes(THREAD).is_none());
}

#[test]
fn a_page_whose_rows_are_all_deleted_leaves_the_token() {
    let mut state = test_state();
    install(&mut state, messages(101..=150), true);
    state.page_reads.begin(THREAD, ReadId::next());
    delete(&mut state, 149);
    delete(&mut state, 150);
    install(&mut state, messages(149..=150), true);
    assert_eq!(loaded(&state), (101..=148).collect::<Vec<_>>());
    assert_eq!(token(&state).as_deref(), Some("before-101"));
}

#[test]
fn a_replayed_edit_does_not_undo_a_deletion() {
    let mut state = test_state();
    install(&mut state, messages(101..=150), true);
    let edit = |revision| Change::TranscriptItem(message(120, revision, "agent"));
    deliver(&mut state, edit(5), None);
    let read = ReadId::next();
    state.page_reads.begin(THREAD, read);
    delete(&mut state, 120);
    deliver(&mut state, edit(4), None);
    install(&mut state, messages(101..=150), true);
    assert!(!loaded(&state).contains(&120));
}

#[test]
fn a_row_edited_live_and_then_dropped_with_its_window_keeps_the_edit() {
    let mut state = test_state();
    deliver_rows(&mut state, 1..=10);
    state.page_reads.begin(THREAD, ReadId::next());
    deliver(
        &mut state,
        Change::TranscriptItem(message(9, 5, "agent")),
        None,
    );
    deliver_rows(&mut state, [13]);
    assert_eq!(loaded(&state), [13], "11 and 12 were missed");
    install(&mut state, messages(1..=12), false);
    assert_eq!(loaded(&state), (1..=13).collect::<Vec<_>>());
    let row = state.view.transcript.get("m-9").expect("loaded");
    assert_eq!(row.r#ref, reference("transcript", "m-9", 5));
}

#[test]
fn live_rows_after_the_first_page_of_an_epoch_stay() {
    let mut state = test_state();
    state.table.observe_epoch("one");
    install(&mut state, messages(1..=120), false);
    state.table.observe_epoch("two");
    assert!(state.sync_transcript_epoch());
    let load = begin(&mut state);
    deliver_rows(&mut state, [121, 122]);
    let outcome = install_older(&mut state, load, messages(71..=120), true);
    assert_eq!(outcome, LoadOlder::Loaded { rows: 52 });
    assert_eq!(loaded(&state), (71..=122).collect::<Vec<_>>());
}

#[test]
fn live_rows_of_an_ended_epoch_are_replaced_too() {
    let mut state = test_state();
    state.table.observe_epoch("one");
    deliver_rows(&mut state, 1..=5);
    state.table.observe_epoch("two");
    install(&mut state, messages(1..=3), false);
    assert_eq!(loaded(&state), [1, 2, 3]);
}

#[test]
fn a_page_of_another_epoch_is_dropped() {
    let mut state = test_state();
    state.table.observe_epoch("one");
    install(&mut state, messages(101..=150), true);
    let (load, ask) = begin(&mut state);
    let mut foreign = page(messages(51..=100), true);
    foreign.at = Some(v1::Cursor {
        stream_epoch: "two".into(),
        ..Default::default()
    });
    let step = state.install_older(THREAD, load, foreign, &ask);
    assert!(matches!(step, Ok(Step::Done(LoadOlder::Superseded))));
    assert!(!window(&state).older().loading);
    assert_eq!(loaded(&state).len(), 50);
}

#[test]
fn only_a_refused_token_is_forgotten() {
    let mut state = test_state();
    install(&mut state, messages(101..=150), true);
    let before = window(&state).coverage().generation;
    let fail = |state: &mut State, error: ClientError| {
        let (load, _) = begin(state);
        assert!(state.fail_older(THREAD, load, &error));
        assert_eq!(window(state).older().error, Some(error.to_string()));
    };
    fail(&mut state, ClientError::Transport("lost".into()));
    assert_eq!(token(&state).as_deref(), Some("before-101"));
    assert_eq!(window(&state).coverage().generation, before);
    fail(&mut state, ClientError::InvalidPageCut("expired".into()));
    assert_eq!(token(&state), None);
    assert_ne!(window(&state).coverage().generation, before);
    assert!(window(&state).older().has_more);
}

/// The snapshot of before stays published, so everything the install changes is copied.
#[test]
fn an_older_page_costs_the_same_at_any_window_length() {
    let costs = [1_000, 100_000].map(|loaded_rows| {
        let mut state = test_state();
        let base = 1_000_000;
        install(&mut state, messages(base..base + loaded_rows), true);
        let load = begin(&mut state);
        let rows = messages(base - 50..base);
        let published = state.view.clone();
        let (outcome, cost) = measure(|| install_older(&mut state, load, rows, true));
        assert_eq!(outcome, LoadOlder::Loaded { rows: 50 });
        assert_eq!(published.transcript.len() as u64, loaded_rows);
        eprintln!("{loaded_rows} loaded rows: {cost:?}");
        cost
    });
    for cost in costs {
        assert_eq!(cost.rows_visited, 50, "the page's own chunk: {cost:?}");
        assert_eq!((cost.row_pointers_cloned, cost.bodies_cloned), (0, 0));
        // The index of ids grows with the logarithm of the window.
        assert!(cost.trie_entries_cloned <= 50 * 128, "{cost:?}");
    }
    let [short, long] = costs;
    let spine = |cost: Counters| Counters {
        spine_pointers_cloned: 0,
        trie_entries_cloned: 0,
        ..cost
    };
    assert_eq!(spine(short), spine(long));
}
