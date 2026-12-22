//! From a request id to the row of the message it sent.

use std::sync::Arc;

use super::helpers::{reference, test_state};
use super::transcript_support::*;
use crate::store::{PendingCommand, PendingPhase, PendingPreview, State};
use crate::v1;
use crate::v1::event::Change;

fn send(state: &mut State, request_id: &str) {
    let pending = PendingCommand {
        client_request_id: request_id.into(),
        method: "send",
        target: None,
        phase: PendingPhase::Sending,
        preview: PendingPreview::None,
    };
    Arc::make_mut(&mut state.view.pending).insert(request_id.into(), pending);
}

fn owner_row(state: &mut State, ordinal: u64, request_id: &str) {
    let row = Change::TranscriptItem(message(ordinal, 1, "owner"));
    deliver(state, row, Some(request_id));
}

fn receipt(state: &mut State, ordinal: u64, request_id: &str) {
    let receipt = v1::Receipt {
        client_request_id: request_id.into(),
        phase: Some(v1::ReceiptPhase::Accepted as i32),
        result: reference("transcript", &format!("m-{ordinal}"), 1),
        ..Default::default()
    };
    deliver(state, Change::Receipt(receipt), Some(request_id));
}

#[test]
fn a_row_before_its_receipt_settles_the_send() {
    let mut state = test_state();
    send(&mut state, "r1");
    owner_row(&mut state, 1, "r1");
    assert_eq!(state.view.request_rows.get("r1"), Some("m-1"));
    assert!(state.view.pending.is_empty());
    receipt(&mut state, 1, "r1");
    assert_eq!(state.view.request_rows.get("r1"), Some("m-1"));
    assert!(state.view.pending.is_empty());
}

#[test]
fn a_row_after_its_receipt_settles_the_send() {
    let mut state = test_state();
    send(&mut state, "r1");
    receipt(&mut state, 1, "r1");
    assert_eq!(state.view.request_rows.get("r1"), None);
    assert_eq!(state.view.pending["r1"].phase, PendingPhase::Accepted);
    owner_row(&mut state, 1, "r1");
    assert_eq!(state.view.request_rows.get("r1"), Some("m-1"));
    assert!(state.view.pending.is_empty());
}

#[test]
fn a_row_before_the_window_settles_the_send_and_is_named() {
    let mut state = test_state();
    install(&mut state, messages(10..=12), true);
    send(&mut state, "r1");
    owner_row(&mut state, 3, "r1");
    assert_eq!(loaded(&state), [10, 11, 12]);
    assert!(state.view.pending.is_empty());
    assert_eq!(state.view.request_rows.get("r1"), Some("m-3"));
}

#[test]
fn only_the_first_owner_message_of_a_request_counts() {
    let mut state = test_state();
    let agent = Change::TranscriptItem(message(1, 1, "agent"));
    deliver(&mut state, agent, Some("r1"));
    assert!(state.view.request_rows.is_empty());
    owner_row(&mut state, 2, "r1");
    owner_row(&mut state, 3, "r1");
    assert_eq!(state.view.request_rows.get("r1"), Some("m-2"));

    let mut row = message(4, 1, "principal-7");
    if let Some(v1::transcript_item::Body::Text(text)) = &mut row.body {
        text.author_role = Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32);
    }
    deliver(&mut state, Change::TranscriptItem(row), Some("r2"));
    assert_eq!(state.view.request_rows.get("r2"), Some("m-4"));
}

#[test]
fn the_oldest_of_257_requests_is_evicted() {
    let mut state = test_state();
    for ordinal in 1..=256 {
        owner_row(&mut state, ordinal, &format!("r{ordinal}"));
    }
    assert_eq!(state.view.request_rows.get("r1"), Some("m-1"));
    owner_row(&mut state, 257, "r257");
    assert_eq!(state.view.request_rows.len(), 256);
    assert_eq!(state.view.request_rows.get("r1"), None);
    assert_eq!(state.view.request_rows.get("r2"), Some("m-2"));
    assert_eq!(state.view.request_rows.get("r257"), Some("m-257"));
}

#[test]
fn a_deleted_row_is_no_longer_named() {
    let mut state = test_state();
    install(&mut state, messages(10..=12), true);
    owner_row(&mut state, 3, "outside");
    owner_row(&mut state, 13, "inside");
    delete(&mut state, 3);
    delete(&mut state, 13);
    assert!(state.view.request_rows.is_empty());
}

#[test]
fn a_new_epoch_clears_the_rows() {
    let mut state = test_state();
    owner_row(&mut state, 1, "r1");
    state.table.observe_epoch("one");
    state.sync_transcript_epoch();
    assert_eq!(state.view.request_rows.get("r1"), Some("m-1"), "same epoch");
    state.table.observe_epoch("two");
    owner_row(&mut state, 2, "r2");
    assert_eq!(state.view.request_rows.get("r1"), None);
    assert_eq!(state.view.request_rows.get("r2"), Some("m-2"));
}
