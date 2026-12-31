use super::*;

fn sample_action_prompt_request(id: &str, source_id: &str) -> v1::OwnerRequest {
    v1::OwnerRequest {
        r#ref: r("owner_request", id, 1),
        source_id: source_id.into(),
        blocking: true,
        body: Some(v1::owner_request::Body::ActionPrompt(
            v1::ActionPromptBody {
                dedup_key: format!("browser.origin:{id}"),
                category: "browser.origin".into(),
                severity: Some(v1::PromptSeverity::ActionRequired as i32),
                surface: Some(v1::PromptSurface::NeedsYou as i32),
                title: "Browser setup".into(),
                body: "Open settings or dismiss.".into(),
                details: vec![v1::PromptDetail {
                    label: "Origin".into(),
                    value: "https://example.test".into(),
                    monospace: true,
                }],
                actions: vec![
                    v1::PromptAction {
                        action_id: "dismiss".into(),
                        label: "Dismiss".into(),
                        style: Some(v1::PromptActionStyle::Secondary as i32),
                        behavior: Some(v1::prompt_action::Behavior::Resolve(true)),
                        keeps_open: false,
                    },
                    v1::PromptAction {
                        action_id: "open_settings".into(),
                        label: "Open settings".into(),
                        style: Some(v1::PromptActionStyle::Primary as i32),
                        behavior: Some(v1::prompt_action::Behavior::NavigateRoute(
                            "settings:tools#browser".into(),
                        )),
                        keeps_open: true,
                    },
                    v1::PromptAction {
                        action_id: "docs".into(),
                        label: "Docs".into(),
                        style: Some(v1::PromptActionStyle::Ghost as i32),
                        behavior: Some(v1::prompt_action::Behavior::OpenDocUrl(
                            "https://akort.dev/docs/browser".into(),
                        )),
                        keeps_open: true,
                    },
                ],
            },
        )),
        ..Default::default()
    }
}

#[test]
fn action_prompt_request_validated_budgeted_in_reducer() {
    use akort_client::v1::event::Change;
    use akort_client::{
        ClientError, MAX_ACTION_PROMPT_REQUEST_ROW_BYTES, StoreSnapshot,
        estimate_owner_request_row_bytes,
    };

    let valid = sample_action_prompt_request("ap-ok", "agent-1");
    assert!(estimate_owner_request_row_bytes(&valid) <= MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);

    let mut bad_url = sample_action_prompt_request("ap-bad-url", "agent-1");
    if let Some(v1::owner_request::Body::ActionPrompt(body)) = bad_url.body.as_mut() {
        body.actions[2].behavior = Some(v1::prompt_action::Behavior::OpenDocUrl(
            "http://akort.dev/docs/browser".into(),
        ));
    }
    let mut bad_route = sample_action_prompt_request("ap-bad-route", "agent-1");
    if let Some(v1::owner_request::Body::ActionPrompt(body)) = bad_route.body.as_mut() {
        body.actions[1].behavior = Some(v1::prompt_action::Behavior::NavigateRoute(
            "not:a-valid-route".into(),
        ));
    }
    let mut bad_resolve = sample_action_prompt_request("ap-bad-resolve", "agent-1");
    if let Some(v1::owner_request::Body::ActionPrompt(body)) = bad_resolve.body.as_mut() {
        body.actions[0].keeps_open = true;
    }
    let mut oversized = sample_action_prompt_request("ap-oversized", "agent-1");
    if let Some(v1::owner_request::Body::ActionPrompt(body)) = oversized.body.as_mut() {
        body.body = "b".repeat(akort_proto::MAX_ACTION_PROMPT_BODY_BYTES);
        body.details = (0..akort_proto::MAX_ACTION_PROMPT_DETAILS)
            .map(|i| v1::PromptDetail {
                label: format!("l{i}").repeat(20),
                value: "v".repeat(akort_proto::MAX_ACTION_PROMPT_DETAIL_VALUE_BYTES),
                monospace: false,
            })
            .collect();
        body.actions[2].behavior = Some(v1::prompt_action::Behavior::OpenDocUrl(format!(
            "https://akort.dev/{}",
            "a".repeat(akort_proto::MAX_ACTION_PROMPT_DOC_URL_BYTES - 20)
        )));
        akort_proto::validate_action_prompt_body(body).expect("fits per-field limits");
    }
    assert!(estimate_owner_request_row_bytes(&oversized) > MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);

    let mut view = StoreSnapshot::default();
    let before = view.requests.clone();
    for (n, request) in [bad_url, bad_route, bad_resolve, oversized]
        .into_iter()
        .enumerate()
    {
        assert!(matches!(
            view.try_apply_change(Change::OwnerRequest(request)),
            Err(ClientError::InvalidArgument(_))
        ));
        assert_eq!(view.rejected_malformed_events, n as u64 + 1);
        assert!(view.stale.contains("requests"));
    }
    assert!(Arc::ptr_eq(&before, &view.requests));

    view.try_apply_change(Change::OwnerRequest(valid))
        .expect("valid action prompt admitted");
    assert_eq!(view.open_action_prompts().len(), 1);
}

#[tokio::test]
async fn shadow_seed_action_prompt_validates_answers() {
    use akort_client::{AkortClient, ScenarioInput, ShadowBackend};

    let (client, controls) = ShadowBackend::atlas();
    let req_id = "req-action-prompt-test";
    let mut seq = 0u64;
    let mut answer = |ans: v1::request_answer::Answer| {
        seq += 1;
        let client = client.clone();
        let meta = v1::CommandMeta {
            client_request_id: format!("0195f2c0-0000-7000-8000-{seq:012}"),
            device_id: "desktop-local".into(),
            target: Some(v1::Target {
                environment_id: "env-local".into(),
                entity_id: Some(req_id.into()),
                ..Default::default()
            }),
            expected_revision: 1,
        };
        async move {
            client
                .answer_request(v1::AnswerRequestRequest {
                    meta: Some(meta),
                    request_id: req_id.into(),
                    answer: Some(v1::RequestAnswer { answer: Some(ans) }),
                })
                .await
                .unwrap()
        }
    };

    controls
        .inject(ScenarioInput::SeedActionPrompt(Box::new(
            sample_action_prompt_request(req_id, "agent-location-stream"),
        )))
        .await
        .expect("seed valid action prompt");

    let bad_key = answer(v1::request_answer::Answer::OptionKey("unknown".into())).await;
    assert_eq!(
        bad_key.issue.and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );
    let nav_key = answer(v1::request_answer::Answer::OptionKey(
        "open_settings".into(),
    ))
    .await;
    assert_eq!(
        nav_key.issue.and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );
    let approval = answer(v1::request_answer::Answer::Approval(
        v1::ApprovalDecision::AllowOnce as i32,
    ))
    .await;
    assert_eq!(
        approval.issue.and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );
    let ok = answer(v1::request_answer::Answer::OptionKey("dismiss".into())).await;
    assert_eq!(ok.phase, Some(v1::ReceiptPhase::Completed as i32));
}

#[tokio::test]
async fn shadow_answer_request_rejects_oversized_action_prompt_resolution() {
    use akort_client::{AkortClient, ScenarioInput, ShadowBackend};

    let (client, controls) = ShadowBackend::atlas();
    let req_id = "req-action-prompt-oversized-res";
    controls
        .inject(ScenarioInput::SeedActionPrompt(Box::new(
            sample_action_prompt_request(req_id, "agent-location-stream"),
        )))
        .await
        .expect("seed valid action prompt");

    let oversized_device = "d".repeat(akort_proto::MAX_ACTION_PROMPT_RESOLUTION_BYTES);
    let oversized_client = client.clone().with_device_id(oversized_device.clone());
    let rejected = oversized_client
        .answer_request(v1::AnswerRequestRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: "0195f2c0-0000-7000-8000-000000000101".into(),
                device_id: oversized_device,
                target: Some(v1::Target {
                    environment_id: "env-local".into(),
                    entity_id: Some(req_id.into()),
                    ..Default::default()
                }),
                expected_revision: 1,
            }),
            request_id: req_id.into(),
            answer: Some(v1::RequestAnswer {
                answer: Some(v1::request_answer::Answer::OptionKey("dismiss".into())),
            }),
        })
        .await
        .unwrap();
    assert_eq!(
        rejected.issue.and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );

    // Prompt remains open at revision 1 and can still be resolved by a normal-sized device.
    let ok = client
        .answer_request(v1::AnswerRequestRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: "0195f2c0-0000-7000-8000-000000000102".into(),
                device_id: "desktop-local".into(),
                target: Some(v1::Target {
                    environment_id: "env-local".into(),
                    entity_id: Some(req_id.into()),
                    ..Default::default()
                }),
                expected_revision: 1,
            }),
            request_id: req_id.into(),
            answer: Some(v1::RequestAnswer {
                answer: Some(v1::request_answer::Answer::OptionKey("dismiss".into())),
            }),
        })
        .await
        .unwrap();
    assert_eq!(ok.phase, Some(v1::ReceiptPhase::Completed as i32));
}

#[tokio::test]
async fn shadow_open_non_blocking_prompt_does_not_keep_the_agent_parked() {
    use crate::common::{agent, meta, phase, shadow, state, target};
    use akort_client::ScenarioInput;
    use akort_client::shadow::atlas::{AGENT_LOCATION_STREAM, REQUEST_REFRESH};

    let (client, controls) = shadow();
    for (id, blocking) in [("ap-passive", false), ("ap-blocking", true)] {
        let mut request = sample_action_prompt_request(id, AGENT_LOCATION_STREAM);
        request.blocking = blocking;
        controls
            .inject(ScenarioInput::SeedActionPrompt(Box::new(request)))
            .await
            .expect("seed action prompt");
    }

    for (request_id, key, expected) in [
        (REQUEST_REFRESH, "every-5s", v1::AgentState::NeedsYou),
        ("ap-blocking", "dismiss", v1::AgentState::Running),
    ] {
        let receipt = client
            .answer_request(v1::AnswerRequestRequest {
                meta: meta(
                    v1::Target {
                        entity_id: Some(request_id.into()),
                        ..target()
                    },
                    1,
                ),
                request_id: request_id.into(),
                answer: Some(v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::OptionKey(key.into())),
                }),
            })
            .await
            .unwrap();
        assert_eq!(phase(&receipt), v1::ReceiptPhase::Completed);
        assert_eq!(
            state(&agent(&client, AGENT_LOCATION_STREAM).await),
            expected,
            "after answering {request_id}"
        );
    }
}
