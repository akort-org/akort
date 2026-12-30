//! A receipt that cannot be read is no outcome: the draft waits, shows why, and settles with a readable one.

use std::sync::Arc;

use akort_client::shadow::atlas::THREAD_COORDINATOR;
use akort_mobile_ffi::*;

use super::wave4_ffi::{FakeState, Malformed, fake_session, queue_offline_in, send_error};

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
