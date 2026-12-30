//! A draft reaches only the host it was written for, at most once, and stays on screen until it is settled.

use std::sync::Arc;

use akort_client::shadow::atlas::*;
use akort_client::{Command, DeviceStorage, LocalBatch, PendingIntent, v1};
use akort_mobile_ffi::*;

use super::support::QueueMessage;
use super::wave4_ffi::{
    FakeState, QueueMode, TIMEOUT, fake_session, load_agents, queue_offline_in, send_error,
};

fn queue(
    session: &MobileSession,
    environment_id: &str,
    text: &str,
    id: &str,
) -> Result<MobileReceipt, MobileError> {
    session.queue_message_fenced(
        environment_id.to_owned(),
        THREAD_COORDINATOR.to_owned(),
        text.to_owned(),
        id.to_owned(),
    )
}

fn ids(receipts: &[MobileReceipt]) -> Vec<&str> {
    receipts
        .iter()
        .map(|receipt| receipt.client_request_id.as_str())
        .collect()
}

#[test]
fn a_draft_written_for_another_host_is_neither_stored_nor_sent() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    load_agents(&session);
    for is_offline in [true, false] {
        session.set_offline(is_offline);
        let refused = queue(
            &session,
            "env-before-the-switch",
            "hello",
            &new_request_id(),
        );
        assert!(matches!(refused, Err(MobileError::Conflict { .. })));
        assert!(session.snapshot().outbox.is_empty());
    }
    let sent = session.send_message(
        "env-before-the-switch".to_owned(),
        THREAD_COORDINATOR.to_owned(),
        "hello".to_owned(),
    );
    assert!(matches!(sent, Err(MobileError::Conflict { .. })));
    assert!(state.queued.lock().is_empty() && state.staged.lock().is_empty());
    session.close();
}

#[test]
fn a_draft_carries_the_owner_epoch_of_its_mission_and_no_revision() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    load_agents(&session);
    let epoch = session.store().snapshot().missions[MISSION_LIVE].owner_epoch;
    assert_ne!(epoch, 0);
    let id = new_request_id();
    let receipt = queue(&session, ENV_LOCAL, "hello", &id).unwrap();
    assert_eq!(receipt.phase, MobileReceiptPhase::Completed);
    let wire = state.queued.lock().pop().unwrap().meta.unwrap();
    assert_eq!((wire.client_request_id, wire.expected_revision), (id, 0));
    assert_eq!(wire.target.unwrap().owner_epoch, epoch);
    session.close();
}

#[test]
fn a_draft_without_a_known_mission_or_a_request_id_is_refused() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    load_agents(&session);
    let unknown = session.queue_message_fenced(
        ENV_LOCAL.to_owned(),
        "thread-unknown".to_owned(),
        "hello".to_owned(),
        new_request_id(),
    );
    assert!(matches!(unknown, Err(MobileError::NotFound { .. })));
    let unnamed = queue(&session, ENV_LOCAL, "hello", "tap-1");
    assert!(matches!(unnamed, Err(MobileError::InvalidArgument { .. })));
    assert!(session.snapshot().outbox.is_empty());
    assert!(state.queued.lock().is_empty());
    session.close();
}

#[test]
fn a_draft_written_while_suspended_waits_in_the_outbox() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    load_agents(&session);
    session.suspend().unwrap();
    let id = new_request_id();
    let receipt = queue(&session, ENV_LOCAL, "hello", &id).unwrap();
    assert_eq!(receipt.phase, MobileReceiptPhase::PendingOffline);
    assert_eq!(send_error(&session, &id), None);
    assert!(state.queued.lock().is_empty());
    session.close();
}

#[test]
fn two_submissions_of_one_draft_at_once_are_one_message() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    load_agents(&session);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    *state.queue_mode.lock() = QueueMode::Gate {
        entered: entered_tx,
        release: release_rx,
    };
    let id = new_request_id();
    let submit = || {
        let (session, id) = (session.clone(), id.clone());
        std::thread::spawn(move || queue(&session, ENV_LOCAL, "hello", &id))
    };
    let first = submit();
    entered_rx
        .recv_timeout(TIMEOUT)
        .expect("the first submission reached the host");
    assert_eq!(session.snapshot().outbox[0].body, "hello");
    let second = submit();
    release_tx.send(()).unwrap();

    for submission in [first, second] {
        let receipt = submission.join().unwrap().unwrap();
        assert_eq!(receipt.client_request_id, id);
        assert_eq!(receipt.phase, MobileReceiptPhase::Completed);
    }
    assert_eq!(*state.delivered.lock(), 1);
    assert_eq!(state.queued.lock().len(), 1);
    assert_eq!(state.staged.lock().len(), 1);
    assert!(session.snapshot().outbox.is_empty());
    session.close();
}

#[test]
fn a_request_id_never_carries_a_second_text() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state);
    let id = queue_offline_in(&session, THREAD_COORDINATOR, "hello");
    session.set_offline(true);
    let other = queue(&session, ENV_LOCAL, "good bye", &id);
    assert!(matches!(other, Err(MobileError::Conflict { .. })));
    assert_eq!(session.snapshot().outbox[0].body, "hello");
    session.close();
}

#[test]
fn a_lost_reply_and_a_repeat_of_the_same_id_are_one_delivery() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    load_agents(&session);
    *state.lost_replies.lock() = 1;
    let id = new_request_id();
    for _ in 0..2 {
        let receipt = queue(&session, ENV_LOCAL, "hello", &id).unwrap();
        assert_eq!(receipt.phase, MobileReceiptPhase::Completed);
    }
    assert_eq!(*state.delivered.lock(), 1);
    assert_eq!(state.queued.lock().len(), 1);
    assert!(session.snapshot().outbox.is_empty());
    session.close();
}

#[test]
fn an_empty_lookup_sends_nothing_and_keeps_the_draft_with_the_reason() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let id = queue_offline_in(&session, THREAD_COORDINATOR, "hello");
    *state.empty_lookups.lock() = true;
    assert!(session.flush_outbox().unwrap().is_empty());
    assert!(state.queued.lock().is_empty());
    let error = send_error(&session, &id).unwrap();
    assert!(error.contains("empty receipt lookup"), "{error}");

    *state.empty_lookups.lock() = false;
    assert_eq!(ids(&session.flush_outbox().unwrap()), [&id]);
    assert_eq!(*state.delivered.lock(), 1);
    session.close();
}

/// Stores a send that may not be repeated and whose outcome was never read.
fn leave_unresolved(session: &MobileSession) -> String {
    let id = new_request_id();
    let command = Command::Send(v1::SendRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: id.clone(),
            ..Default::default()
        }),
        ..Default::default()
    });
    assert!(!command.resend_eligible());
    let mut batch = LocalBatch::new(session.scope().clone());
    batch.put_intents.push(PendingIntent {
        client_request_id: id.clone(),
        method: command.method().to_owned(),
        payload: command.encode(),
    });
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(session.storage().commit(batch)).unwrap();
    id
}

#[test]
fn an_unresolved_request_is_kept_and_shown_while_independent_drafts_leave() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let one = queue_offline_in(&session, THREAD_COORDINATOR, "to the coordinator");
    let two = queue_offline_in(&session, THREAD_MAP_VIEW, "to the map view");
    let unresolved = leave_unresolved(&session);

    let receipts = session.flush_outbox().unwrap();
    assert_eq!(ids(&receipts), [&one, &two]);
    assert_eq!(*state.delivered.lock(), 2);
    let snapshot = session.snapshot();
    assert!(snapshot.outbox.is_empty());
    let error = snapshot.outbox_error.unwrap();
    assert!(error.contains(&unresolved) && error.contains("held for validation"));
    let storage = session.storage();
    assert!(storage.has_pending_intent(session.scope(), &unresolved));
    session.close();
}

#[test]
fn a_draft_that_fails_holds_back_only_the_later_ones_of_its_thread() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let first = queue_offline_in(&session, THREAD_COORDINATOR, "first");
    let second = queue_offline_in(&session, THREAD_COORDINATOR, "second");
    let elsewhere = queue_offline_in(&session, THREAD_MAP_VIEW, "elsewhere");
    *state.fail_ids.lock() = [first.clone()].into();

    assert_eq!(ids(&session.flush_outbox().unwrap()), [&elsewhere]);
    assert!(send_error(&session, &first).unwrap().contains("reply lost"));
    assert_eq!(send_error(&session, &second), None);

    let third = new_request_id();
    let waiting = queue(&session, ENV_LOCAL, "third", &third).unwrap();
    assert_eq!(waiting.phase, MobileReceiptPhase::PendingOffline);

    state.fail_ids.lock().clear();
    let receipts = session.flush_outbox().unwrap();
    assert_eq!(ids(&receipts), [&first, &second, &third]);
    assert_eq!(*state.delivered.lock(), 4);
    assert!(session.snapshot().outbox.is_empty());
    session.close();
}
