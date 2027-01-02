//! A receipt that cannot be read is no outcome: the draft waits, shows why, and settles with a readable one.

use std::sync::Arc;

use akort_client::ClientError;
use akort_client::shadow::atlas::{REQUEST_REFRESH, THREAD_COORDINATOR};
use akort_mobile_ffi::*;

use super::outbox::TempDir;
use super::wave4_ffi::{
    FakeState, Malformed, TIMEOUT, fake_client, fake_session, queue_offline_in, ready, send_error,
    session_on,
};

#[test]
fn a_draft_outlives_every_malformed_receipt_and_settles_with_a_valid_one() {
    for malformed in [
        Malformed::NoPhase,
        Malformed::UnknownPhase,
        Malformed::OtherRequest,
    ] {
        let state = Arc::new(FakeState::default());
        let (session, _) = fake_session(state.clone());
        let id = queue_offline_in(&session, THREAD_COORDINATOR, "hello");
        *state.malformed_receipts.lock() = malformed;
        // The first flush reads the reply of the send, the second one replays the recorded request.
        for _ in 0..2 {
            assert!(session.flush_outbox().unwrap().is_empty(), "{malformed:?}");
            let error = send_error(&session, &id).unwrap();
            assert!(error.contains("malformed receipt"), "{error}");
            let draft = &session.snapshot().outbox[0];
            assert_eq!((draft.body.as_str(), &draft.refused_code), ("hello", &None));
            let storage = session.storage();
            assert!(storage.has_pending_intent(session.scope(), &id));
        }

        *state.malformed_receipts.lock() = Malformed::Sound;
        let receipts = session.flush_outbox().unwrap();
        assert_eq!(receipts[0].client_request_id, id);
        assert_eq!(receipts[0].phase, MobileReceiptPhase::Completed);
        assert!(session.snapshot().outbox.is_empty());
        assert_eq!(*state.delivered.lock(), 1, "{malformed:?}");
        session.close();
    }
}

#[test]
fn a_valid_receipt_on_the_event_stream_settles_a_draft_whose_reply_is_malformed() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let id = queue_offline_in(&session, THREAD_COORDINATOR, "hello");
    *state.malformed_receipts.lock() = Malformed::NoPhase;
    *state.stream_has_receipts.lock() = true;
    session.flush_outbox().unwrap();
    session
        .wait_until(|snapshot| snapshot.outbox.is_empty(), TIMEOUT)
        .unwrap();
    let storage = session.storage();
    assert!(!storage.has_pending_intent(session.scope(), &id));
    assert_eq!(*state.delivered.lock(), 1);
    session.close();
}

/// Nobody knows whether the answer arrived, so the phone keeps it, also over a restart.
#[test]
fn a_typed_answer_stays_on_the_phone_while_its_outcome_is_unknown() {
    let (dir, state) = (TempDir::new(), Arc::new(FakeState::default()));
    *state.answer_reply.lock() = Some(Box::new(|_| Err(ClientError::Transport("lost".into()))));
    *state.empty_lookups.lock() = true;
    *state.lookups_fail_after_send.lock() = true;
    let storage = || Arc::new(MobileDeviceStorage::file_backed(dir.path()).unwrap());
    let session = session_on(fake_client(state.clone()).0, storage());
    ready(&session);
    let text = "the staging key is plum-orchid".to_owned();
    let answer = MobileRequestAnswer::CustomText { text: text.clone() };
    session
        .answer_request(REQUEST_REFRESH.to_owned(), answer)
        .unwrap_err();
    session.close();
    let sent = state.answered.lock().pop().expect("it was sent");
    let id = sent.meta.unwrap().client_request_id;
    assert!(storage().has_pending_intent(session.scope(), &id));
    let bytes: Vec<String> = text.bytes().map(|byte| byte.to_string()).collect();
    let files = std::fs::read_dir(dir.path()).unwrap().flatten();
    let mut files = files.filter_map(|file| std::fs::read_to_string(file.path()).ok());
    assert!(files.any(|file| file.contains(&bytes.join(",")) || file.contains(&text)));
}
