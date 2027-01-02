//! Like the daemon, the shadow takes an answer in the owner's own words only as the text itself.

use super::*;
use crate::atlas::{REQUEST_REFRESH, REQUEST_SNAPSHOTS};

fn answer(request_id: &str, kind: &str, text: &str) -> v1::AnswerRequestRequest {
    v1::AnswerRequestRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            target: Some(v1::Target {
                environment_id: ENV_LOCAL.to_owned(),
                ..Default::default()
            }),
            expected_revision: 1,
            device_id: crate::identity::DEFAULT_DESKTOP_DEVICE_ID.to_owned(),
        }),
        request_id: request_id.to_owned(),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::CustomRef(v1::Ref {
                kind: kind.to_owned(),
                id: text.to_owned(),
                ..Default::default()
            })),
        }),
    }
}

#[tokio::test]
async fn a_typed_answer_is_taken_and_an_unreadable_one_leaves_the_request_open() {
    let (backend, controls) = ShadowBackend::atlas();
    let long = "y".repeat(32 * 1024 + 1);
    for (request_id, kind, text, refusal) in [
        (REQUEST_REFRESH, "staged_batch", "b1", Some("cannot read")),
        (REQUEST_REFRESH, "custom_answer", " \n", Some("empty")),
        (
            REQUEST_REFRESH,
            "custom_answer",
            long.as_str(),
            Some("32 KiB"),
        ),
        (REQUEST_REFRESH, "custom_answer", "Every 10 s", None),
        (REQUEST_SNAPSHOTS, "custom_answer", "Only once", None),
    ] {
        let receipt = backend
            .answer_request(answer(request_id, kind, text))
            .await
            .expect("receipt");
        match (&receipt.issue, refusal) {
            (None, None) => {}
            (Some(issue), Some(part)) => {
                assert_eq!(issue.code, Some(v1::IssueCode::InvalidArgument as i32));
                let provider = issue.provider.as_ref().expect("a reason");
                assert!(provider.reason_code.contains(part), "{provider:?}");
            }
            (issue, _) => panic!("{request_id} {kind}: {issue:?}"),
        }
        let world = controls.shared.world.lock();
        let open = world.requests[request_id].resolution.is_none();
        assert_eq!(open, refusal.is_some(), "{request_id} {kind}");
    }
}
