use std::sync::Arc;

use super::helpers::{
    account_source, browser_request, guide, guide_witness, model_request, reference, tab_binding,
    update_status,
};
use crate::store::bounded::check_row;
use crate::store::validate::check_owner_request;
use crate::store::{
    MAX_ACCOUNT_SOURCE_ROW_BYTES, MAX_ACTION_PROMPT_REQUEST_ROW_BYTES,
    MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES, MAX_DESIGN_GATE_ROW_BYTES,
    MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES, MAX_PR_GUIDE_ENTRY_ROW_BYTES, MAX_REQUESTS_RESIDENCY,
    MAX_SCHEDULED_TASK_ROW_BYTES, MAX_TAB_BINDINGS, StoreSnapshot,
    estimate_account_source_row_bytes, estimate_design_gate_row_bytes,
    estimate_import_manifest_row_bytes, estimate_model_approval_policy_row_bytes,
    estimate_owner_request_row_bytes, estimate_plan_adoption_row_bytes,
    estimate_pr_guide_entry_row_bytes, estimate_scheduled_task_row_bytes,
};
use crate::v1::event::Change;
use crate::{ClientError, v1};

#[test]
fn wave4_row_estimates_fit_their_budgets_at_wire_limits() {
    let mut source = account_source("s", 1, 0);
    source.base_url = Some(format!(
        "https://{}.example.com",
        "a".repeat(akort_proto::MAX_ACCOUNT_BASE_URL_BYTES - 32)
    ));
    source.secret_ref = Some(format!(
        "vault:{}",
        "k".repeat(akort_proto::MAX_SECRET_REF_BYTES - 6)
    ));
    source.upstream_identity = "u".repeat(akort_proto::MAX_PROVIDER_ACCOUNT_ID_BYTES);
    assert!(estimate_account_source_row_bytes(&source) <= MAX_ACCOUNT_SOURCE_ROW_BYTES);

    let witness = v1::RedBeforeGreen {
        test_command: "c".repeat(akort_proto::MAX_TEST_COMMAND_BYTES),
        test_ids: vec!["t".repeat(akort_proto::MAX_TEST_IDS_JSON_BYTES - 4)],
        red_at_sha: "a".repeat(40),
        red_exit_code: 1,
        red_output_digest: "d".repeat(64),
        red_excerpt: "r".repeat(akort_proto::MAX_TEST_EXCERPT_BYTES),
        green_at_sha: "b".repeat(40),
        green_exit_code: 0,
        green_output_digest: "d".repeat(64),
        green_excerpt: "g".repeat(akort_proto::MAX_TEST_EXCERPT_BYTES),
    };
    akort_proto::validate_red_before_green(&witness).expect("witness at the wire limits");
    let entry = v1::GuideEntry {
        red_before_green: Some(witness),
        title: "t".repeat(512),
        summary: "s".repeat(2048),
        ..guide("g", "pr", 0)
    };
    assert!(estimate_pr_guide_entry_row_bytes(&entry) <= MAX_PR_GUIDE_ENTRY_ROW_BYTES);
    let mut view = StoreSnapshot::default();
    view.apply_pr_guide_entry(entry)
        .expect("fits the guide budget");

    let spam = v1::RedBeforeGreen {
        test_ids: vec![String::new(); akort_proto::MAX_TEST_IDS_JSON_BYTES / 3],
        ..guide_witness()
    };
    let spam_entry = v1::GuideEntry {
        red_before_green: Some(spam),
        ..guide("spam", "pr", 1)
    };
    assert!(
        estimate_pr_guide_entry_row_bytes(&spam_entry) > MAX_PR_GUIDE_ENTRY_ROW_BYTES,
        "Vec<String> headers count toward the budget"
    );
    assert!(view.apply_pr_guide_entry(spam_entry).is_err());

    assert!(
        estimate_design_gate_row_bytes(&v1::DesignGate {
            reason: Some("r".repeat(akort_proto::MAX_DESIGN_WAIVER_REASON_BYTES)),
            ..Default::default()
        }) <= MAX_DESIGN_GATE_ROW_BYTES
    );
    for bytes in [
        estimate_model_approval_policy_row_bytes(&Default::default()),
        estimate_plan_adoption_row_bytes(&Default::default()),
        estimate_import_manifest_row_bytes(&Default::default()),
    ] {
        assert!(bytes <= 1024, "{bytes}");
    }
}

#[test]
fn bounded_upsert_skips_stale_and_oversized_rows_without_cloning_the_map() {
    let mut view = StoreSnapshot::default();
    view.apply_account_source(account_source("a", 2, 0))
        .unwrap();
    let before = view.account_sources.clone();

    view.apply_account_source(account_source("a", 1, 5))
        .unwrap();
    assert!(Arc::ptr_eq(&before, &view.account_sources), "stale row");
    view.apply_account_source(account_source("a", 2, 0))
        .unwrap();
    assert!(Arc::ptr_eq(&before, &view.account_sources), "unchanged row");

    let mut oversized = account_source("b", 1, 0);
    oversized.label = "x".repeat(MAX_ACCOUNT_SOURCE_ROW_BYTES);
    assert!(matches!(
        view.apply_account_source(oversized),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut invalid = account_source("c", 1, 0);
    invalid.harness_key = "nope".into();
    assert!(view.apply_account_source(invalid).is_err());
    assert!(Arc::ptr_eq(&before, &view.account_sources), "refused rows");
}

#[test]
fn bounded_upsert_evicts_deterministically_at_the_residency_cap() {
    let mut view = StoreSnapshot::default();
    for i in 0..MAX_TAB_BINDINGS {
        view.apply_tab_binding(tab_binding(&format!("t{i:04}"), "m"))
            .unwrap();
    }
    assert_eq!(view.tab_bindings.len(), MAX_TAB_BINDINGS);
    view.apply_tab_binding(tab_binding("t0000", "m2")).unwrap();
    assert_eq!(
        view.tab_bindings.len(),
        MAX_TAB_BINDINGS,
        "update keeps rows"
    );
    view.apply_tab_binding(tab_binding("z", "m")).unwrap();
    assert_eq!(view.tab_bindings.len(), MAX_TAB_BINDINGS);
    assert!(!view.tab_bindings.contains_key("t0000"));
    assert!(view.tab_bindings.contains_key("z"));
}

#[test]
fn keyless_and_malformed_wave4_rows_are_refused() {
    let mut view = StoreSnapshot::default();
    let keyless = v1::BrowserTabBinding {
        r#ref: None,
        ..tab_binding("x", "m")
    };
    assert!(view.apply_tab_binding(keyless.clone()).is_err());
    assert!(view.replace_tab_bindings(vec![keyless]).is_err());

    let mut bad_kind = tab_binding("t", "m");
    bad_kind.attachment = Some(99);
    assert!(view.apply_tab_binding(bad_kind).is_err());
    assert!(
        view.apply_thread_read_grant(v1::ThreadReadGrant {
            r#ref: reference("thread_read_grant", "g", 1),
            thread_id: "th".into(),
            grantee_id: "agent".into(),
            grantee_kind: Some(42),
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        view.apply_import_manifest(v1::ImportManifest {
            r#ref: reference("import_manifest", "im", 1),
            status: Some(77),
            ..Default::default()
        })
        .is_err()
    );
    let item = v1::ImportItem {
        r#ref: reference("import_item", "ii", 1),
        manifest_id: "im".into(),
        source_path: "a.jsonl".into(),
        ..Default::default()
    };
    assert!(
        view.apply_import_item(v1::ImportItem {
            source_path: String::new(),
            ..item.clone()
        })
        .is_err()
    );
    assert!(
        view.apply_import_item(v1::ImportItem {
            disposition: Some(9),
            ..item.clone()
        })
        .is_err()
    );
    view.apply_import_item(item).unwrap();
    assert!(
        view.apply_pr_guide_entry(v1::GuideEntry {
            title: String::new(),
            ..guide("g", "pr", 0)
        })
        .is_err()
    );
    let artifact = v1::DesignArtifact {
        r#ref: reference("design_artifact", "a", 1),
        node_id: "n".into(),
        source: Some(v1::design_artifact::Source::Path("ui/a.akd".into())),
        ..Default::default()
    };
    for broken in [
        v1::DesignArtifact {
            source: None,
            ..artifact.clone()
        },
        v1::DesignArtifact {
            source: Some(v1::design_artifact::Source::Path(".akd".into())),
            ..artifact.clone()
        },
        v1::DesignArtifact {
            source: Some(v1::design_artifact::Source::Path("ui/.akd".into())),
            ..artifact.clone()
        },
        v1::DesignArtifact {
            source: Some(v1::design_artifact::Source::Path(
                "ui/a.akort.design.json".into(),
            )),
            ..artifact.clone()
        },
        v1::DesignArtifact {
            source: Some(v1::design_artifact::Source::ExternalRef(String::new())),
            ..artifact.clone()
        },
        v1::DesignArtifact {
            node_id: String::new(),
            ..artifact.clone()
        },
    ] {
        assert!(view.apply_design_artifact(broken).is_err());
    }
    let gate = |state| v1::DesignGate {
        target: Some(v1::Target {
            entity_id: Some("n".into()),
            ..Default::default()
        }),
        state,
        ..Default::default()
    };
    assert!(view.apply_design_gate(gate(Some(12))).is_err());
    assert!(view.apply_design_gate(v1::DesignGate::default()).is_err());
    view.apply_design_gate(gate(Some(v1::DesignGateState::Approved as i32)))
        .unwrap();
    for broken in [
        v1::UpdateStatus::default(),
        v1::UpdateStatus {
            phase: Some(99),
            ..update_status()
        },
        v1::UpdateStatus {
            pending_target: Some(99),
            ..update_status()
        },
        v1::UpdateStatus {
            policy: Some(v1::UpdatePolicy {
                channel: Some(99),
                ..Default::default()
            }),
            ..update_status()
        },
    ] {
        assert!(view.apply_update_status(broken).is_err());
    }
    assert!(view.update_status.is_none());
}

#[test]
fn approval_bodies_are_validated_budgeted_and_capped() {
    let mut view = StoreSnapshot::default();
    assert!(
        estimate_owner_request_row_bytes(&model_request("m"))
            <= MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES
    );
    assert!(
        estimate_owner_request_row_bytes(&browser_request("b"))
            <= MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES
    );
    let mut oversized = browser_request("big");
    if let Some(v1::owner_request::Body::BrowserOrigin(body)) = oversized.body.as_mut() {
        body.summary = "s".repeat(MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES);
    }
    let mut unbound = model_request("unbound");
    if let Some(v1::owner_request::Body::ModelApproval(body)) = unbound.body.as_mut() {
        body.binding = None;
    }
    let mut bad_tool = browser_request("tool");
    if let Some(v1::owner_request::Body::BrowserOrigin(body)) = bad_tool.body.as_mut() {
        body.tool = Some(999);
    }
    let before = view.requests.clone();
    for (n, request) in [oversized, unbound, bad_tool].into_iter().enumerate() {
        assert!(matches!(
            view.try_apply_change(Change::OwnerRequest(request)),
            Err(ClientError::InvalidArgument(_))
        ));
        assert_eq!(view.rejected_malformed_events, n as u64 + 1);
    }
    assert!(Arc::ptr_eq(&before, &view.requests));
    assert!(view.stale.contains("requests"));

    for i in 0..MAX_REQUESTS_RESIDENCY {
        let mut request = v1::OwnerRequest {
            r#ref: reference("owner_request", &format!("r{i:05}"), 1),
            ..Default::default()
        };
        if i == 10 {
            request.resolution = Some(Default::default());
        }
        view.apply_change(Change::OwnerRequest(request));
    }
    view.apply_change(Change::OwnerRequest(model_request("z")));
    assert_eq!(view.requests.len(), MAX_REQUESTS_RESIDENCY);
    assert!(
        !view.requests.contains_key("r00010"),
        "resolved rows go first"
    );
    assert!(view.requests.contains_key("r00000"));
    view.apply_change(Change::OwnerRequest(model_request("zz")));
    assert_eq!(view.requests.len(), MAX_REQUESTS_RESIDENCY + 1);
    assert!(view.requests.contains_key("r00000"));
}

#[test]
fn f716_guide_budget_counts_allocated_capacity() {
    let mut tight = guide("g", "pr", 0);
    tight.red_before_green = Some(guide_witness());
    let baseline = estimate_pr_guide_entry_row_bytes(&tight);
    let mut ids = Vec::with_capacity(4096);
    let mut id = String::with_capacity(32 * 1024);
    id.push('t');
    ids.push(id);
    let mut padded = tight.clone();
    if let Some(w) = padded.red_before_green.as_mut() {
        w.test_ids = ids;
    }
    let padded_bytes = estimate_pr_guide_entry_row_bytes(&padded);
    assert!(padded_bytes >= baseline + (32 * 1024 - 1) + 4095 * std::mem::size_of::<String>());
    assert!(padded_bytes > MAX_PR_GUIDE_ENTRY_ROW_BYTES);
    assert!(
        StoreSnapshot::default()
            .apply_pr_guide_entry(padded)
            .is_err()
    );
}

#[test]
fn f717_thread_read_grants_require_a_grantee_kind() {
    let mut view = StoreSnapshot::default();
    let grant = v1::ThreadReadGrant {
        r#ref: reference("thread_read_grant", "g", 1),
        thread_id: "th".into(),
        grantee_id: "agent".into(),
        grantee_kind: None,
        ..Default::default()
    };
    assert_eq!(
        view.apply_thread_read_grant(grant.clone()),
        Err(ClientError::InvalidArgument(
            "thread_read_grant.grantee_kind is required".into()
        ))
    );
    view.apply_thread_read_grant(v1::ThreadReadGrant {
        grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
        ..grant
    })
    .unwrap();
}

#[test]
fn scheduled_task_row_budget_matches_proto_limits_and_accounts_for_weekdays() {
    assert_eq!(
        MAX_SCHEDULED_TASK_ROW_BYTES,
        akort_proto::MAX_SCHEDULE_TASK_RECORD_BYTES
    );
    let mut base = v1::ScheduledTask {
        id: "sched-0001".into(),
        project_id: "proj-0001".into(),
        bound_mission_id: Some("mission-0001".into()),
        title: "t".repeat(akort_proto::MAX_SCHEDULE_TITLE_BYTES),
        prompt: "p".repeat(akort_proto::MAX_SCHEDULE_PROMPT_BYTES),
        trigger: Some(v1::ScheduledTaskTrigger {
            kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
                v1::FixedTimeTrigger {
                    time_of_day: "09:30".into(),
                    weekdays: vec![],
                    timezone: "z".repeat(akort_proto::MAX_SCHEDULE_TIMEZONE_BYTES),
                },
            )),
        }),
        enabled: true,
        last_run_status: Some(v1::ScheduledTaskRunStatus::Failed as i32),
        last_run_mission_id: Some("mission-0002".into()),
        last_error: Some("e".repeat(akort_proto::MAX_SCHEDULE_ERROR_BYTES)),
        client_request_id: "0195f2c0-0000-7000-8000-000000000001".into(),
        revision: 1,
        ..Default::default()
    };
    let without_weekdays = estimate_scheduled_task_row_bytes(&base);
    base.trigger = Some(v1::ScheduledTaskTrigger {
        kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
            v1::FixedTimeTrigger {
                time_of_day: "09:30".into(),
                weekdays: vec![0, 1, 2, 3, 4, 5, 6],
                timezone: "z".repeat(akort_proto::MAX_SCHEDULE_TIMEZONE_BYTES),
            },
        )),
    });
    let with_weekdays = estimate_scheduled_task_row_bytes(&base);
    assert_eq!(with_weekdays - without_weekdays, 7 * 4);
    assert!(with_weekdays <= MAX_SCHEDULED_TASK_ROW_BYTES);
    check_row(&base).expect("max-size fixed-time task passes admission");
}

fn action_prompt_request(id: &str) -> v1::OwnerRequest {
    v1::OwnerRequest {
        r#ref: reference("owner_request", id, 1),
        body: Some(v1::owner_request::Body::ActionPrompt(
            v1::ActionPromptBody {
                dedup_key: "browser.origin:example".into(),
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
fn action_prompt_body_is_validated_and_budgeted() {
    let valid = action_prompt_request("ap-ok");
    let baseline = estimate_owner_request_row_bytes(&valid);
    assert!(baseline <= MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);
    let mut view = StoreSnapshot::default();
    view.try_apply_change(Change::OwnerRequest(valid.clone()))
        .expect("valid action prompt is admitted");

    let mut padded = valid.clone();
    if let Some(v1::owner_request::Body::ActionPrompt(p)) = padded.body.as_mut() {
        p.dedup_key.push_str("12");
        p.category.push_str("ab");
        p.title.push_str("!!");
        p.body.push_str("xyz");
        p.details[0].label.push('L');
        p.details[0].value.push_str("VV");
        p.actions[0].action_id.push('x');
        p.actions[0].label.push_str("yy");
        p.actions[1].behavior = Some(v1::prompt_action::Behavior::NavigateRoute(
            "settings:tools#browser?extra".into(),
        ));
        p.actions[2].behavior = Some(v1::prompt_action::Behavior::OpenDocUrl(
            "https://akort.dev/docs/browser/more".into(),
        ));
    }
    let expected_delta = 2 + 2 + 2 + 3 + 1 + 2 + 1 + 2 + 6 + 5;
    assert_eq!(
        estimate_owner_request_row_bytes(&padded) - baseline,
        expected_delta
    );

    let mut with_extra_detail = valid.clone();
    if let Some(v1::owner_request::Body::ActionPrompt(p)) = with_extra_detail.body.as_mut() {
        p.details.push(v1::PromptDetail {
            label: "k".into(),
            value: "v".into(),
            monospace: false,
        });
    }
    assert_eq!(
        estimate_owner_request_row_bytes(&with_extra_detail) - baseline,
        std::mem::size_of::<v1::PromptDetail>() + 2
    );

    let mut bad_url = action_prompt_request("ap-bad-url");
    if let Some(v1::owner_request::Body::ActionPrompt(p)) = bad_url.body.as_mut() {
        p.actions[2].behavior = Some(v1::prompt_action::Behavior::OpenDocUrl(
            "http://akort.dev/docs".into(),
        ));
    }
    let mut bad_resolve = action_prompt_request("ap-bad-resolve");
    if let Some(v1::owner_request::Body::ActionPrompt(p)) = bad_resolve.body.as_mut() {
        p.actions[0].keeps_open = true;
    }
    let mut oversized = action_prompt_request("ap-oversized");
    if let Some(v1::owner_request::Body::ActionPrompt(p)) = oversized.body.as_mut() {
        p.body = "b".repeat(akort_proto::MAX_ACTION_PROMPT_BODY_BYTES);
        p.details = (0..akort_proto::MAX_ACTION_PROMPT_DETAILS)
            .map(|i| v1::PromptDetail {
                label: format!("l{i}").repeat(20),
                value: "v".repeat(akort_proto::MAX_ACTION_PROMPT_DETAIL_VALUE_BYTES),
                monospace: false,
            })
            .collect();
        p.actions[2].behavior = Some(v1::prompt_action::Behavior::OpenDocUrl(format!(
            "https://akort.dev/{}",
            "a".repeat(akort_proto::MAX_ACTION_PROMPT_DOC_URL_BYTES - 20)
        )));
        akort_proto::validate_action_prompt_body(p).expect("fits per-field limits");
    }
    assert!(estimate_owner_request_row_bytes(&oversized) > MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);

    let before = view.requests.clone();
    for (n, req) in [bad_url, bad_resolve, oversized].into_iter().enumerate() {
        assert!(matches!(
            view.try_apply_change(Change::OwnerRequest(req)),
            Err(ClientError::InvalidArgument(_))
        ));
        assert_eq!(view.rejected_malformed_events, n as u64 + 1);
    }
    assert!(Arc::ptr_eq(&before, &view.requests));
}

fn pad_action_prompt_row(request: &mut v1::OwnerRequest, target: usize) {
    let need = target
        .checked_sub(akort_proto::action_prompt_request_budget_bytes(request))
        .expect("row starts below the target");
    let Some(v1::owner_request::Body::ActionPrompt(prompt)) = request.body.as_mut() else {
        panic!("not an action prompt");
    };
    let in_body = need.min(akort_proto::MAX_ACTION_PROMPT_BODY_BYTES - prompt.body.len());
    prompt.body.push_str(&"b".repeat(in_body));
    let Some(v1::prompt_action::Behavior::OpenDocUrl(url)) = prompt.actions[2].behavior.as_mut()
    else {
        panic!("third action opens a doc url");
    };
    url.push_str(&"u".repeat(need - in_body));
    akort_proto::validate_action_prompt_body(prompt).expect("fits per-field limits");
    assert_eq!(
        akort_proto::action_prompt_request_budget_bytes(request),
        target
    );
}

#[test]
fn action_prompt_admission_matches_the_daemon_budget_at_both_boundaries() {
    let open_max = akort_proto::MAX_ACTION_PROMPT_UNRESOLVED_ROW_BYTES;
    let mut open = action_prompt_request("ap-boundary");
    if let Some(v1::owner_request::Body::ActionPrompt(p)) = open.body.as_mut() {
        p.details = (0..akort_proto::MAX_ACTION_PROMPT_DETAILS)
            .map(|i| v1::PromptDetail {
                label: format!("l{i}"),
                value: "v".repeat(akort_proto::MAX_ACTION_PROMPT_DETAIL_VALUE_BYTES),
                monospace: false,
            })
            .collect();
    }
    let mut resolved = open.clone();
    resolved.resolution = Some(v1::RequestResolution {
        actor_id: "a".repeat(512),
        device_id: "d".repeat(1_024),
        resolved_at: Some(prost_types::Timestamp {
            seconds: 1_800_000_000,
            nanos: 999_999_999,
        }),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey("k".repeat(64))),
        }),
    });
    assert_eq!(
        estimate_owner_request_row_bytes(&resolved),
        estimate_owner_request_row_bytes(&open)
    );
    for (base, size, admitted) in [
        (&open, open_max, true),
        (&open, open_max + 1, false),
        (&open, MAX_ACTION_PROMPT_REQUEST_ROW_BYTES, false),
        (&resolved, open_max + 1, true),
        (&resolved, MAX_ACTION_PROMPT_REQUEST_ROW_BYTES, true),
        (&resolved, MAX_ACTION_PROMPT_REQUEST_ROW_BYTES + 1, false),
    ] {
        let mut row = base.clone();
        pad_action_prompt_row(&mut row, size);
        assert_eq!(
            estimate_owner_request_row_bytes(&row),
            akort_proto::estimate_action_prompt_request_row_bytes(&row)
        );
        if row.resolution.is_some() && size == MAX_ACTION_PROMPT_REQUEST_ROW_BYTES {
            use prost::Message;
            assert!(row.encoded_len() > MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);
        }
        let daemon = akort_proto::validate_action_prompt_owner_request_budget(&row);
        assert_eq!(daemon.is_ok(), admitted, "daemon budget at {size}");
        assert_eq!(
            check_owner_request(&row).is_ok(),
            admitted,
            "client admission at {size}"
        );
    }
}
