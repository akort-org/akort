//! What goes stale when changes are lost, whatever the way they were lost.

use super::helpers::{reference, test_state};
use super::transcript_support::*;
use crate::store::State;
use crate::sync::{Collection, InterestSpec, SyncAction};
use crate::transcripts::{LoadOlder, ReadId};
use crate::v1;
use crate::v1::event::Change;
use crate::v1::server_frame::Frame;

const EVERYTHING: &str = "environment";
const CHAT: &str = "chat";

fn spec(interest_id: &str) -> InterestSpec {
    let is_chat = interest_id == CHAT;
    InterestSpec {
        interest_id: interest_id.into(),
        collection: if is_chat {
            Collection::Transcript
        } else {
            Collection::All
        },
        target: v1::Target {
            thread_id: is_chat.then(|| THREAD.to_owned()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 0,
    }
}

fn frame(state: &mut State, frame: Frame) -> Vec<SyncAction> {
    let actions = state.table.on_frame(v1::ServerFrame { frame: Some(frame) });
    state.follow_feeds();
    actions
}

fn ready(state: &mut State, interest_id: &str, cursor: u64) {
    let ready = v1::SubscribeReady {
        interest_id: interest_id.into(),
        generation: state.table.generation(interest_id).unwrap(),
        snapshot_cursor: cursor,
        stream_epoch: "epoch-1".into(),
    };
    frame(state, Frame::Ready(ready));
}

/// The load of a fresh cut is over.
fn loaded_at(state: &mut State, interest_id: &str, cursor: u64) {
    ready(state, interest_id, cursor);
    let generation = state.table.generation(interest_id).unwrap();
    state.table.snapshot_installed(interest_id, generation);
    state.table.applied(interest_id, generation, cursor);
    state.follow_feeds();
}

fn gap(state: &mut State, interest_id: &str, reason: &str) {
    let gap = v1::GapFrame {
        interest_id: interest_id.into(),
        generation: state.table.generation(interest_id).unwrap(),
        reason: reason.into(),
        ..Default::default()
    };
    frame(state, Frame::Gap(gap));
}

/// The environment is live and the thread was loaded and left.
fn followed() -> State {
    let mut state = test_state();
    state.table.subscribe(spec(EVERYTHING));
    loaded_at(&mut state, EVERYTHING, 5);
    install(&mut state, messages(1..=100), false);
    assert!(!window(&state).is_stale());
    state
}

fn ordinals(state: &State) -> Vec<u64> {
    window(state).rows().map(|row| row.ordinal).collect()
}

/// After 101 to 103 were missed, 104 must not stand next to 100, and nothing disappears before a page comes.
fn assert_no_hole(state: &mut State) {
    assert!(window(state).is_stale());
    deliver_rows(state, [104]);
    assert_eq!(ordinals(state), (1..=100).collect::<Vec<_>>());
    let summary = state.view.thread_summaries.get(THREAD).unwrap();
    assert_eq!(summary.newest(), Some((104, "m-104")));
    deliver(
        state,
        Change::TranscriptItem(message(100, 2, "agent")),
        None,
    );
    let summary = state.view.thread_summaries.get(THREAD).unwrap();
    assert_eq!(summary.latest_line().unwrap(), "message 104 v1");
    install(state, messages(55..=104), true);
    assert_eq!(ordinals(state), (1..=104).collect::<Vec<_>>());
    assert!(!window(state).is_stale());
    assert_eq!(loaded(state).len(), 104);
}

#[test]
fn a_gap_outdates_a_thread_that_only_the_environment_follows() {
    let mut state = followed();
    gap(&mut state, EVERYTHING, "replay_unavailable");
    assert_no_hole(&mut state);
}

#[test]
fn a_load_that_starts_over_outdates_it() {
    let mut state = followed();
    state.table.rebase(EVERYTHING);
    state.follow_feeds();
    assert_no_hole(&mut state);
}

#[test]
fn a_reconnect_without_a_cursor_outdates_it() {
    let mut state = followed();
    state.table.observe_epoch("one");
    state.table.observe_epoch("two");
    state.table.reconnect();
    state.follow_feeds();
    assert_no_hole(&mut state);
}

#[test]
fn a_resume_the_host_refuses_outdates_it() {
    let mut state = followed();
    state.table.reconnect();
    state.follow_feeds();
    assert!(!window(&state).is_stale(), "the host may replay everything");
    ready(&mut state, EVERYTHING, 9);
    assert_no_hole(&mut state);
}

#[test]
fn a_resumed_overflow_and_a_resumed_connection_miss_nothing() {
    let mut state = followed();
    gap(&mut state, EVERYTHING, "overflow");
    assert!(!window(&state).is_stale());
    ready(&mut state, EVERYTHING, 5);
    state.table.reconnect();
    state.follow_feeds();
    ready(&mut state, EVERYTHING, 5);
    assert!(!window(&state).is_stale());
    deliver_rows(&mut state, [101]);
    assert_eq!(loaded(&state).len(), 101);
}

#[test]
fn a_thread_with_a_live_interest_of_its_own_stays_up_to_date() {
    let mut state = followed();
    state.table.subscribe(spec(CHAT));
    loaded_at(&mut state, CHAT, 5);
    gap(&mut state, EVERYTHING, "replay_unavailable");
    loaded_at(&mut state, EVERYTHING, 9);
    assert!(!window(&state).is_stale());
    gap(&mut state, CHAT, "replay_unavailable");
    assert!(!window(&state).is_stale(), "the environment follows it");
}

#[test]
fn a_thread_that_nothing_follows_any_more_is_stale() {
    let mut state = test_state();
    state.table.subscribe(spec(CHAT));
    loaded_at(&mut state, CHAT, 5);
    install(&mut state, messages(1..=5), false);
    state.table.close(CHAT);
    state.follow_feeds();
    assert!(window(&state).is_stale());
}

/// The page may be from before the cut, and nothing delivers what happened between.
#[test]
fn a_page_read_across_the_start_of_the_environment_stays_stale() {
    let mut state = test_state();
    state.table.subscribe(spec(EVERYTHING));
    install(&mut state, messages(1..=100), false);
    state.view.mark_thread_stale(THREAD);
    let load = ReadId::next();
    let walk = state.begin_older(THREAD, load).expect("begins");
    assert!(walk.ask.token.is_none(), "it asks for the newest page");
    loaded_at(&mut state, EVERYTHING, 5);
    let page = v1::ListTranscriptResponse {
        rows: messages(1..=100),
        ..Default::default()
    };
    let installed = state.install_older(THREAD, load, page, &walk.ask);
    assert!(installed.is_ok());
    assert!(window(&state).is_stale());
    deliver_rows(&mut state, [103]);
    assert_eq!(ordinals(&state).last(), Some(&100));
    assert_eq!(
        state.begin_older(THREAD, ReadId::next()).err(),
        None::<LoadOlder>,
        "a stale window may still find older ones"
    );
}

#[test]
fn a_deleted_row_does_not_come_back_with_a_stale_window() {
    let mut state = followed();
    gap(&mut state, EVERYTHING, "replay_unavailable");
    let read = ReadId::next();
    state.page_reads.begin(THREAD, read);
    let row = reference("transcript", "m-60", 0).unwrap();
    deliver(&mut state, Change::Deleted(row), None);
    install(&mut state, messages(51..=100), true);
    state.page_reads.end(THREAD, read);
    assert!(!loaded(&state).contains(&60));
    assert_eq!(loaded(&state).len(), 99);
}
