mod approvals_support;

use akort_client::shadow::atlas::{AGENT_MAP_VIEW, MISSION_LIVE};
use akort_client::{ScenarioInput, StoreSnapshot};
use akort_gpui::session::{PanelTab, SettingsPage};
use akort_gpui::v1;
use akort_gpui::v1 as gpui_v1;
use akort_gpui::views::needs_you::{
    MAX_VISIBLE_REVERSE_ITEMS, active_browser_tab_bindings, confirm_focused_request,
    format_browser_origin_card, format_model_approval_labels, request_matches_approvals_filter,
    resolved_model_approvals, visible_slice_len,
};
use akort_gpui::views::settings::{ModelPolicyDraft, build_model_approval_policy};
use gpui::TestAppContext;
use std::collections::BTreeMap;
use std::sync::Arc;

use approvals_support::open_harness;

fn model_binding() -> gpui_v1::ModelApprovalBinding {
    gpui_v1::ModelApprovalBinding {
        route_spec: "role:builder/primary".to_owned(),
        selected_model: "gpt-6.3-astra".to_owned(),
        reasoning_effort: "high".to_owned(),
        account_id: "acct-codex-north".to_owned(),
        account_generation: 8,
        policy_revision: 2,
        role_key: "builder".to_owned(),
    }
}

fn model_body() -> gpui_v1::ModelApprovalBody {
    gpui_v1::ModelApprovalBody {
        role_key: "builder".to_owned(),
        primary_model: "claude-opus".to_owned(),
        binding: Some(model_binding()),
    }
}

fn tab_binding(id: &str, origin: &str) -> gpui_v1::BrowserTabBinding {
    gpui_v1::BrowserTabBinding {
        r#ref: Some(gpui_v1::Ref {
            kind: "tab_binding".to_owned(),
            id: id.to_owned(),
            revision: 2,
            environment_id: String::new(),
        }),
        actor_id: AGENT_MAP_VIEW.to_owned(),
        mission_id: MISSION_LIVE.to_owned(),
        profile_id: "profile-1".to_owned(),
        tab_id: "tab-14".to_owned(),
        frame_id: "frame-0".to_owned(),
        document_id: "doc-9".to_owned(),
        origin: origin.to_owned(),
        attachment: Some(gpui_v1::BrowserTabAttachment::UserAttached as i32),
        external_origin_approval: Some(gpui_v1::ExternalOriginApproval::Pending as i32),
    }
}

fn owner_request(id: &str, body: gpui_v1::owner_request::Body) -> gpui_v1::OwnerRequest {
    gpui_v1::OwnerRequest {
        r#ref: Some(gpui_v1::Ref {
            kind: "owner_request".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: String::new(),
        }),
        source_id: AGENT_MAP_VIEW.to_owned(),
        blocking: true,
        created_at: Some(Default::default()),
        body: Some(body),
        ..Default::default()
    }
}

fn snapshot_with_request(id: &str, req: gpui_v1::OwnerRequest) -> StoreSnapshot {
    let mut requests = BTreeMap::new();
    requests.insert(id.to_owned(), req);
    StoreSnapshot {
        requests: Arc::new(requests),
        ..Default::default()
    }
}

#[test]
fn owner_request_snapshot_is_constructible() {
    let snap = snapshot_with_request(
        "r-1",
        owner_request(
            "r-1",
            gpui_v1::owner_request::Body::ModelApproval(model_body()),
        ),
    );
    assert_eq!(snap.requests.len(), 1);
}

#[test]
fn approvals_filter_matches_all_approval_kinds() {
    let approval = owner_request(
        "r-approval",
        gpui_v1::owner_request::Body::Approval(gpui_v1::ApprovalBody::default()),
    );
    let grant = owner_request(
        "r-grant",
        gpui_v1::owner_request::Body::Grant(gpui_v1::GrantBody::default()),
    );
    let model = owner_request(
        "r-model",
        gpui_v1::owner_request::Body::ModelApproval(model_body()),
    );
    let browser = owner_request(
        "r-browser",
        gpui_v1::owner_request::Body::BrowserOrigin(gpui_v1::BrowserOriginApprovalBody::default()),
    );
    let decision = owner_request(
        "r-decision",
        gpui_v1::owner_request::Body::Decision(gpui_v1::DecisionBody::default()),
    );
    let ci = owner_request(
        "r-ci",
        gpui_v1::owner_request::Body::FailedCi(gpui_v1::FailedCiBody::default()),
    );

    for req in [&approval, &grant, &model, &browser] {
        assert!(
            request_matches_approvals_filter(req),
            "approval filter should match {}",
            req.r#ref.as_ref().unwrap().id
        );
    }
    assert!(!request_matches_approvals_filter(&decision));
    assert!(!request_matches_approvals_filter(&ci));
}

#[test]
fn model_approval_labels_format_allow_and_standard_fallback() {
    let labels = format_model_approval_labels(&model_body());
    assert_eq!(labels.allow_label, "Allow gpt-6.3-astra (high)");
    assert_eq!(labels.fallback_label, "Use standard builder (claude-opus)");
    assert_eq!(labels.route_spec, "role:builder/primary");
    assert_eq!(labels.account_id, "acct-codex-north");
    assert_eq!(labels.policy_revision, 2);
    assert_eq!(labels.account_generation, 8);

    let mut no_effort = model_body();
    no_effort.binding.as_mut().unwrap().reasoning_effort.clear();
    assert_eq!(
        format_model_approval_labels(&no_effort).allow_label,
        "Allow gpt-6.3-astra"
    );

    let mut absent_effort = model_body();
    absent_effort.binding.as_mut().unwrap().reasoning_effort = "<absent>".to_owned();
    assert_eq!(
        format_model_approval_labels(&absent_effort).allow_label,
        "Allow gpt-6.3-astra"
    );
}

#[test]
fn browser_origin_card_formats_bound_and_target_origins() {
    let body = gpui_v1::BrowserOriginApprovalBody {
        binding: Some(tab_binding("bind-1", "https://maps.example")),
        tool: Some(gpui_v1::BrowserTool::Navigate as i32),
        target_origin: "https://pay.example".to_owned(),
        summary: "Open the payment page".to_owned(),
    };
    let card = format_browser_origin_card(&body);
    assert_eq!(card.tool_label, "Navigate");
    assert_eq!(card.bound_origin, "https://maps.example");
    assert_eq!(card.target_origin, "https://pay.example");
    assert_eq!(card.binding_id, "bind-1");
    assert_eq!(card.profile_id, "profile-1");
    assert_eq!(card.tab_id, "tab-14");
    assert_eq!(card.frame_id, "frame-0");
    assert_eq!(card.attachment_label, "User-attached tab");
    assert_eq!(card.summary, "Open the payment page");
}

#[test]
fn reverse_states_surface_resolved_model_approvals_and_bindings_deterministically() {
    let resolved = |id: &str, decision: gpui_v1::ApprovalDecision| {
        owner_request(
            id,
            gpui_v1::owner_request::Body::ModelApproval(model_body()),
        )
        .tap_resolution(Some(gpui_v1::RequestResolution {
            actor_id: "owner".to_owned(),
            device_id: "desktop".to_owned(),
            resolved_at: Some(Default::default()),
            answer: Some(gpui_v1::RequestAnswer {
                answer: Some(gpui_v1::request_answer::Answer::Approval(decision as i32)),
            }),
        }))
    };
    let open = owner_request(
        "r-open",
        gpui_v1::owner_request::Body::ModelApproval(model_body()),
    );
    let mut requests = BTreeMap::new();
    requests.insert(
        "r-a".to_owned(),
        resolved("r-a", gpui_v1::ApprovalDecision::Deny),
    );
    requests.insert(
        "r-b".to_owned(),
        resolved("r-b", gpui_v1::ApprovalDecision::AllowOnce),
    );
    requests.insert("r-open".to_owned(), open);
    let mut bindings = BTreeMap::new();
    bindings.insert(
        "bind-b".to_owned(),
        tab_binding("bind-b", "https://z.example"),
    );
    bindings.insert(
        "bind-a".to_owned(),
        tab_binding("bind-a", "https://a.example"),
    );
    let snapshot = StoreSnapshot {
        requests: Arc::new(requests),
        tab_bindings: Arc::new(bindings),
        ..Default::default()
    };

    let resolved_rows = resolved_model_approvals(&snapshot);
    let ids: Vec<&str> = resolved_rows
        .iter()
        .map(|(req, _, _)| req.r#ref.as_ref().unwrap().id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["r-b", "r-a"],
        "resolved list is newest-first and deterministic"
    );
    assert_eq!(
        resolved_rows[0]
            .2
            .answer
            .as_ref()
            .and_then(|a| a.answer.as_ref()),
        Some(&gpui_v1::request_answer::Answer::Approval(
            gpui_v1::ApprovalDecision::AllowOnce as i32
        ))
    );
    let active = active_browser_tab_bindings(&snapshot);
    let binding_ids: Vec<&str> = active
        .iter()
        .map(|b| b.r#ref.as_ref().unwrap().id.as_str())
        .collect();
    assert_eq!(binding_ids, ["bind-a", "bind-b"]);
}

trait TapResolution {
    fn tap_resolution(self, resolution: Option<gpui_v1::RequestResolution>) -> Self;
}

impl TapResolution for gpui_v1::OwnerRequest {
    fn tap_resolution(mut self, resolution: Option<gpui_v1::RequestResolution>) -> Self {
        self.resolution = resolution;
        self
    }
}

#[gpui::test]
fn shadow_model_approval_approves_renders_reverse_state_and_updates_policy(
    cx: &mut TestAppContext,
) {
    let mut h = open_harness(cx);
    h.rt.block_on(async {
        h.controls
            .inject(ScenarioInput::SeedModelApprovalPending {
                request_id: "appr-ui-allow".to_owned(),
                agent_id: AGENT_MAP_VIEW.to_owned(),
                mission_id: MISSION_LIVE.to_owned(),
                role_key: "builder".to_owned(),
                model_key: "gpt-6.3-astra".to_owned(),
                account_id: "acct-ui-allow".to_owned(),
                account_generation: 1,
                policy_revision: 1,
            })
            .await
            .expect("seed pending model approval");
    });
    h.settle(cx, "pending model approval", |s| {
        s.open_model_approvals().len() == 1
    });
    let binding = h.session.read_with(&h.vcx, |s, _| {
        let (req, body) = s.open_model_approvals().into_iter().next().expect("card");
        assert_eq!(
            req.r#ref.as_ref().map(|r| r.id.as_str()),
            Some("appr-ui-allow")
        );
        assert_eq!(body.role_key, "builder");
        body.binding.clone().expect("binding")
    });
    h.session.update(&mut h.vcx, |s, cx| {
        s.set_tab(PanelTab::NeedsYou, cx);
    });
    h.vcx.run_until_parked();

    h.session.update(&mut h.vcx, |s, cx| {
        s.approve_model("appr-ui-allow", binding, cx);
    });
    h.settle(cx, "approved model resolution", |s| {
        s.requests
            .get("appr-ui-allow")
            .is_some_and(|r| r.resolution.is_some())
    });
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        let resolved = resolved_model_approvals(&s.snapshot);
        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[0].0.r#ref.as_ref().map(|r| r.id.as_str()),
            Some("appr-ui-allow")
        );
        assert_eq!(
            resolved[0]
                .2
                .answer
                .as_ref()
                .and_then(|a| a.answer.as_ref()),
            Some(&gpui_v1::request_answer::Answer::Approval(
                gpui_v1::ApprovalDecision::AllowOnce as i32
            ))
        );
    });

    h.session.update(&mut h.vcx, |s, cx| {
        s.set_model_approval_policy(
            gpui_v1::ModelApprovalPolicy {
                role_key: "builder".to_owned(),
                model_key: "gpt-6.3-astra".to_owned(),
                require_owner_approval: false,
                min_remaining_quota_pct: None,
                policy_revision: 1,
            },
            cx,
        );
    });
    h.settle_session(cx, "auto-allow policy refresh", |s| {
        s.model_approval_policy("builder", "gpt-6.3-astra")
            .is_some_and(|p| !p.require_owner_approval && p.policy_revision >= 2)
    });
    h.settle_session(cx, "auto-allow policy clear error", |s| {
        s.last_error.is_none()
    });
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        let policy = s
            .model_approval_policy("builder", "gpt-6.3-astra")
            .expect("policy cached");
        assert!(!policy.require_owner_approval);
        assert!(policy.policy_revision >= 2);
    });

    let draft = ModelPolicyDraft {
        role_key: "reviewer".to_owned(),
        model_key: "haiku".to_owned(),
        require_owner_approval: true,
        min_remaining_quota_pct: Some(15),
        policy_revision: 1,
    };
    let policy = build_model_approval_policy(&draft).expect("valid policy draft");
    h.session.update(&mut h.vcx, |s, cx| {
        s.set_model_approval_policy(policy, cx);
    });
    h.settle_session(cx, "reviewer strict policy refresh", |s| {
        s.model_approval_policy("reviewer", "haiku")
            .is_some_and(|p| p.require_owner_approval && p.min_remaining_quota_pct == Some(15))
    });
}

#[gpui::test]
fn shadow_model_approval_deny_surfaces_standard_fallback_reverse_state(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    h.rt.block_on(async {
        h.controls
            .inject(ScenarioInput::SeedModelApprovalPending {
                request_id: "appr-ui-deny".to_owned(),
                agent_id: AGENT_MAP_VIEW.to_owned(),
                mission_id: MISSION_LIVE.to_owned(),
                role_key: "builder".to_owned(),
                model_key: "gpt-6.3-astra".to_owned(),
                account_id: "acct-ui-deny".to_owned(),
                account_generation: 1,
                policy_revision: 1,
            })
            .await
            .expect("seed pending model approval");
    });
    h.settle(cx, "pending denied approval", |s| {
        s.open_model_approvals().len() == 1
    });
    h.session.update(&mut h.vcx, |s, cx| {
        s.deny_model("appr-ui-deny", cx);
    });
    h.settle(cx, "denied model resolution", |s| {
        s.requests
            .get("appr-ui-deny")
            .is_some_and(|r| r.resolution.is_some())
    });
    h.session.read_with(&h.vcx, |s, _| {
        let resolved = resolved_model_approvals(&s.snapshot);
        assert_eq!(resolved.len(), 1);
        assert_eq!(
            resolved[0]
                .2
                .answer
                .as_ref()
                .and_then(|a| a.answer.as_ref()),
            Some(&gpui_v1::request_answer::Answer::Approval(
                gpui_v1::ApprovalDecision::Deny as i32
            ))
        );
    });
}

#[gpui::test]
fn browser_origin_card_binding_reverse_state_and_settings_pages_render(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    let binding = tab_binding("bind-1", "https://maps.example");
    let request = owner_request(
        "req-origin-ui",
        gpui_v1::owner_request::Body::BrowserOrigin(gpui_v1::BrowserOriginApprovalBody {
            binding: Some(binding.clone()),
            tool: Some(gpui_v1::BrowserTool::Navigate as i32),
            target_origin: "https://pay.example".to_owned(),
            summary: "Open the payment page".to_owned(),
        }),
    );
    let snapshot = StoreSnapshot {
        requests: Arc::new(BTreeMap::from([("req-origin-ui".to_owned(), request)])),
        tab_bindings: Arc::new(BTreeMap::from([("bind-1".to_owned(), binding)])),
        ..Default::default()
    };
    h.session.update(&mut h.vcx, |s, cx| {
        s.snapshot = Arc::new(snapshot);
        s.set_tab(PanelTab::NeedsYou, cx);
        cx.notify();
    });
    h.vcx.run_until_parked();
    h.session.read_with(&h.vcx, |s, _| {
        let open = s.open_browser_origin_approvals();
        assert_eq!(open.len(), 1);
        let card = format_browser_origin_card(open[0].1);
        assert_eq!(card.bound_origin, "https://maps.example");
        assert_eq!(card.target_origin, "https://pay.example");
        assert_eq!(card.binding_id, "bind-1");
        assert_eq!(card.attachment_label, "User-attached tab");
        assert!(request_matches_approvals_filter(open[0].0));
        let active = active_browser_tab_bindings(&s.snapshot);
        assert_eq!(active.len(), 1);
        assert_eq!(
            active[0].r#ref.as_ref().map(|r| r.id.as_str()),
            Some("bind-1")
        );
    });

    h.session.update(&mut h.vcx, |s, cx| {
        s.unbind_tab("bind-1", cx);
    });
    h.drive_rt(cx);
    h.session.read_with(&h.vcx, |s, _| {
        assert!(
            s.last_error
                .as_deref()
                .is_some_and(|error| error.contains("unbind tab")),
            "unbind dispatch must surface its result: {:?}",
            s.last_error
        );
    });

    let codex = || "codex".to_owned();
    for page in [
        SettingsPage::Accounts,
        SettingsPage::Provider(codex()),
        SettingsPage::AddAccount(None),
        SettingsPage::AddAccount(Some(codex())),
        SettingsPage::CompareProviders,
        SettingsPage::OtherProviders,
        SettingsPage::Models,
        SettingsPage::App,
        SettingsPage::Keyboard,
        SettingsPage::Tools,
        SettingsPage::Machines,
        SettingsPage::Machine("env-gone".to_owned()),
        SettingsPage::Project("proj-gone".to_owned()),
    ] {
        h.session
            .update(&mut h.vcx, |s, cx| s.open_settings(page.clone(), cx));
        h.vcx.run_until_parked();
        assert!(h.vcx.debug_bounds("settings-scroll").is_some(), "{page:?}");
    }
}

#[allow(dead_code)]
fn assert_v1_alias_is_same() {
    let _: gpui_v1::UpdatePolicy = v1::UpdatePolicy::default();
}

#[gpui::test]
fn needs_you_confirm_focused_request_approves_model_and_browser_origin(cx: &mut TestAppContext) {
    let mut h = open_harness(cx);
    h.rt.block_on(async {
        h.controls
            .inject(ScenarioInput::SeedModelApprovalPending {
                request_id: "req-kbd-model".to_owned(),
                agent_id: AGENT_MAP_VIEW.to_owned(),
                mission_id: MISSION_LIVE.to_owned(),
                role_key: "builder".to_owned(),
                model_key: "gpt-6.3-astra".to_owned(),
                account_id: "acct-codex-north".to_owned(),
                account_generation: 1,
                policy_revision: 1,
            })
            .await
            .expect("seed model approval");
    });
    h.settle_session(cx, "seeded model approval visible", |s| {
        s.open_model_approvals()
            .iter()
            .any(|(r, _)| r.r#ref.as_ref().is_some_and(|rf| rf.id == "req-kbd-model"))
    });
    let model_req = h
        .session
        .read_with(&h.vcx, |s, _| s.snapshot.requests["req-kbd-model"].clone());
    h.session.update(&mut h.vcx, |s, cx| {
        confirm_focused_request(s, &model_req, cx);
    });
    h.settle_session(
        cx,
        "model approval resolved via confirm_focused_request",
        |s| {
            s.snapshot
                .requests
                .get("req-kbd-model")
                .is_some_and(|r| r.resolution.is_some())
        },
    );
    assert_eq!(
        h.session.read_with(&h.vcx, |s, _| s.last_error.clone()),
        None
    );

    // Confirming a BrowserOrigin request dispatches AnswerRequest(AllowOnce) into the store.
    let browser_req = owner_request(
        "req-kbd-browser",
        gpui_v1::owner_request::Body::BrowserOrigin(gpui_v1::BrowserOriginApprovalBody {
            binding: Some(tab_binding("bind-kbd", "https://app.internal")),
            tool: Some(gpui_v1::BrowserTool::Navigate as i32),
            target_origin: "https://external.example".to_owned(),
            summary: "Navigate to external docs".to_owned(),
        }),
    );
    let receipts_before = h.store.snapshot().receipts.len();
    h.session.update(&mut h.vcx, |s, cx| {
        confirm_focused_request(s, &browser_req, cx);
    });
    h.settle(
        cx,
        "browser origin confirm dispatches receipt",
        move |snap| snap.receipts.len() > receipts_before,
    );
}

#[test]
fn needs_you_reverse_state_list_capping_bounds_default_render() {
    assert_eq!(
        visible_slice_len(1024, false, MAX_VISIBLE_REVERSE_ITEMS),
        MAX_VISIBLE_REVERSE_ITEMS
    );
    assert_eq!(
        visible_slice_len(1024, true, MAX_VISIBLE_REVERSE_ITEMS),
        1024
    );
    assert_eq!(visible_slice_len(4, false, MAX_VISIBLE_REVERSE_ITEMS), 4);
    assert_eq!(visible_slice_len(0, false, MAX_VISIBLE_REVERSE_ITEMS), 0);
}
