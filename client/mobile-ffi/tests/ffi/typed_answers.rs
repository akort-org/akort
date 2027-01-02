//! An answer the owner types on the phone travels as its own text, in the form the daemon reads to the agent.

use std::path::Path;
use std::sync::Arc;

use akort_client::shadow::atlas::{ENV_LOCAL, REQUEST_REFRESH, REQUEST_SNAPSHOTS};
use akort_client::{ClientError, v1};
use akort_mobile_ffi::{MobileDeviceStorage, MobileError, MobileReceiptPhase, MobileRequestAnswer};
use parking_lot::Mutex;

use super::outbox::TempDir;
use super::wave4_ffi::{FakeState, fake_client, fake_session, ready, session_on};

const LIMIT: usize = 32 * 1024;

fn typed(text: &str) -> MobileRequestAnswer {
    MobileRequestAnswer::CustomText {
        text: text.to_owned(),
    }
}

#[test]
fn a_typed_answer_carries_its_words_for_a_question_and_a_permission() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let longest = "y".repeat(LIMIT);
    for (request_id, text) in [
        (REQUEST_REFRESH, " Every 10 s,\nbut \"şimdi\" first "),
        (REQUEST_SNAPSHOTS, "Use the staging host"),
        (REQUEST_REFRESH, longest.as_str()),
    ] {
        let receipt = session
            .answer_request(request_id.to_owned(), typed(text))
            .unwrap();
        assert_eq!(receipt.phase, MobileReceiptPhase::Completed);
        let sent = state.answered.lock().pop().unwrap();
        assert_eq!(sent.request_id, request_id);
        let expected = v1::request_answer::Answer::CustomRef(v1::Ref {
            kind: "custom_answer".to_owned(),
            id: text.to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        });
        assert_eq!(sent.answer.and_then(|answer| answer.answer), Some(expected));
    }
    assert!(state.staged.lock().is_empty(), "nothing is left staged");
    session.close();
}

#[test]
fn a_typed_answer_over_the_limit_is_refused_and_not_cut() {
    let state = Arc::new(FakeState::default());
    let (session, _) = fake_session(state.clone());
    let refused = session
        .answer_request(REQUEST_REFRESH.to_owned(), typed(&"y".repeat(LIMIT + 1)))
        .unwrap_err();
    let MobileError::InvalidArgument { message } = &refused else {
        panic!("another error: {refused:?}");
    };
    assert!(message.contains("longer than 32 KiB"), "{message}");
    assert!(state.answered.lock().is_empty(), "nothing was sent");
    session.close();
}

/// Whether any file of the phone's storage holds `text`; a stored command is a JSON list of its bytes.
fn is_on_disk(dir: &Path, text: &str) -> bool {
    let bytes: Vec<String> = text.bytes().map(|byte| byte.to_string()).collect();
    let stored = bytes.join(",");
    let files = std::fs::read_dir(dir).unwrap().flatten();
    files
        .filter_map(|file| std::fs::read_to_string(file.path()).ok())
        .any(|file| file.contains(&stored) || file.contains(text))
}

#[test]
fn a_stored_answer_leaves_the_disk_once_it_is_confirmed_or_refused_for_good() {
    let text = "the staging key is plum-orchid";
    let rejected = |receipt| {
        Ok(v1::Receipt {
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            result: None,
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::InvalidArgument as i32),
                ..Default::default()
            }),
            ..receipt
        })
    };
    let replies: [fn(v1::Receipt) -> Result<v1::Receipt, ClientError>; 3] = [Ok, rejected, |_| {
        Err(ClientError::InvalidArgument("refused".to_owned()))
    }];
    for (case, reply) in replies.into_iter().enumerate() {
        let dir = TempDir::new();
        let path = dir.path();
        let state = Arc::new(FakeState::default());
        let (host, _controls) = fake_client(state.clone());
        let storage = MobileDeviceStorage::file_backed(path.clone()).unwrap();
        let session = session_on(host, Arc::new(storage));
        ready(&session);
        let stored_when_sent = Arc::new(Mutex::new(Vec::new()));
        let seen = stored_when_sent.clone();
        let phone = path.clone();
        *state.answer_reply.lock() = Some(Box::new(move |receipt| {
            seen.lock().push(is_on_disk(&phone, text));
            reply(receipt)
        }));
        let phase = session
            .answer_request(REQUEST_REFRESH.to_owned(), typed(text))
            .map(|receipt| receipt.phase);
        match case {
            0 => assert_eq!(phase.unwrap(), MobileReceiptPhase::Completed),
            1 => assert_eq!(phase.unwrap(), MobileReceiptPhase::Rejected),
            _ => assert!(phase.is_err(), "{phase:?}"),
        }
        assert_eq!(*stored_when_sent.lock(), [true], "stored before it is sent");
        assert!(
            !is_on_disk(&path, text),
            "case {case}: it stays on the disk"
        );
        session.close();
    }
}
