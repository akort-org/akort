use super::*;

#[test]
fn wave4_account_sources_order_status_and_quota_windows() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::event::Change;

    let mut view = StoreSnapshot::default();
    view.apply_account_source(account_source("a", "claude", 1, 1))
        .unwrap();
    view.apply_account_source(account_source("b", "claude", 1, 1))
        .unwrap();
    view.apply_account_source(account_source("c", "claude", 1, 0))
        .unwrap();
    view.apply_account_source(account_source("z", "codex", 1, 0))
        .unwrap();
    let ids = |view: &StoreSnapshot, harness: &str| -> Vec<String> {
        view.account_sources_for_harness(harness)
            .iter()
            .map(|s| s.r#ref.as_ref().unwrap().id.clone())
            .collect()
    };
    assert_eq!(ids(&view, "claude"), ["c", "a", "b"]);
    assert_eq!(ids(&view, "codex"), ["z"]);

    let before = arc_fingerprint(&view);
    view.apply_account_source_order(
        "claude",
        &["a".into(), "b".into(), "c".into(), "missing".into()],
    );
    let after = arc_fingerprint(&view);
    assert_untouched(&before, &after, &["account_sources"]);
    assert_eq!(ids(&view, "claude"), ["a", "b", "c"]);
    assert_eq!(ids(&view, "codex"), ["z"], "other harness untouched");
    assert_eq!(view.account_sources["a"].priority, 0);
    assert_eq!(view.account_sources["b"].priority, 1);
    assert_eq!(view.account_sources["c"].priority, 2);
    assert_eq!(view.account_sources["z"].priority, 0);

    let before = arc_fingerprint(&view);
    view.apply_account_source_order("claude", &["a".into(), "b".into(), "c".into()]);
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    view.apply_account_source_order("claude", &["z".into()]);
    assert_untouched(&before, &arc_fingerprint(&view), &[]);

    let before = arc_fingerprint(&view);
    view.apply_account_source(view.account_sources["a"].clone())
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    let mut bumped = view.account_sources["a"].clone();
    bumped.r#ref.as_mut().unwrap().revision = 2;
    bumped.generation = 2;
    view.apply_account_source(bumped).unwrap();
    assert_untouched(&before, &arc_fingerprint(&view), &["account_sources"]);

    let mut status = StoreSnapshot::default();
    status
        .apply_account_source(account_source("s", "claude", 1, 0))
        .unwrap();
    assert!(status.account_source_status("missing").is_none());
    let none = status.account_source_status("s").unwrap();
    assert!(none.account.is_none());
    assert_eq!(
        none.in_cooldown, None,
        "unmatched source has unknown cooldown"
    );
    assert!(none.quotas.is_empty());

    for (window_key, five, seven) in [
        ("5h", true, false),
        ("five_hour", true, false),
        ("5_hour", true, false),
        ("FIVE_HOUR", true, false),
        ("7d", false, true),
        ("seven_day", false, true),
        ("7_day", false, true),
        ("weekly", false, true),
        ("Weekly", false, true),
        ("daily", false, false),
    ] {
        let mut view = StoreSnapshot::default();
        view.apply_account_source(account_source("s", "claude", 1, 0))
            .unwrap();
        view.apply_change(Change::Account(v1::Account {
            r#ref: r("account", "claude:upstream-s", 1),
            harness_key: "claude".into(),
            status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
            ..Default::default()
        }));
        view.apply_change(Change::QuotaWindow(v1::QuotaWindow {
            r#ref: r("quota", "q-win", 1),
            account_key: "claude:upstream-s".into(),
            window_key: window_key.into(),
            ..Default::default()
        }));
        view.apply_change(Change::QuotaWindow(v1::QuotaWindow {
            r#ref: r("quota", "q-extra", 1),
            account_key: "claude:upstream-s".into(),
            window_key: "other".into(),
            ..Default::default()
        }));
        let status = view.account_source_status("s").unwrap();
        assert!(status.account.is_some());
        assert_eq!(status.in_cooldown, Some(false));
        assert_eq!(status.quotas.len(), 2);
        assert_eq!(
            status
                .window_5h
                .map(|q| q.r#ref.as_ref().unwrap().id.as_str()),
            five.then_some("q-win")
        );
        assert_eq!(
            status
                .window_7d
                .map(|q| q.r#ref.as_ref().unwrap().id.as_str()),
            seven.then_some("q-win")
        );
    }

    let mut cooldown = StoreSnapshot::default();
    cooldown
        .apply_account_source(account_source("s", "claude", 1, 0))
        .unwrap();
    cooldown.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "claude:upstream-s", 1),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        pending_status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    assert_eq!(
        cooldown.account_source_status("s").unwrap().in_cooldown,
        Some(true)
    );
    cooldown.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "claude:upstream-s", 2),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        pending_status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        ..Default::default()
    }));
    assert_eq!(
        cooldown.account_source_status("s").unwrap().in_cooldown,
        Some(true)
    );

    let mut by_id = StoreSnapshot::default();
    by_id
        .apply_account_source(account_source("s", "claude", 1, 0))
        .unwrap();
    by_id.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "s", 1),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    by_id.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "claude:upstream-s", 1),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        ..Default::default()
    }));
    by_id.apply_change(Change::QuotaWindow(v1::QuotaWindow {
        r#ref: r("quota", "q-id", 1),
        account_key: "s".into(),
        window_key: "5h".into(),
        ..Default::default()
    }));
    let resolved = by_id.account_source_status("s").unwrap();
    assert_eq!(
        resolved.account.unwrap().r#ref.as_ref().unwrap().id,
        "s",
        "source_id key wins over the scoped account key"
    );
    assert_eq!(resolved.in_cooldown, Some(true));
    assert_eq!(
        resolved.window_5h.unwrap().r#ref.as_ref().unwrap().id,
        "q-id"
    );
}

#[test]
fn wave4_needs_you_approvals_and_model_policy_revisions() {
    use akort_client::v1::event::Change;
    use akort_client::{NeedsYouKind, StoreSnapshot};

    fn binding() -> v1::ModelApprovalBinding {
        v1::ModelApprovalBinding {
            route_spec: "claude/opus".into(),
            selected_model: "opus".into(),
            reasoning_effort: "high".into(),
            account_id: "acct".into(),
            account_generation: 1,
            policy_revision: 1,
            role_key: "role".into(),
        }
    }
    fn model_body() -> v1::owner_request::Body {
        v1::owner_request::Body::ModelApproval(v1::ModelApprovalBody {
            role_key: "role".into(),
            primary_model: "opus".into(),
            binding: Some(binding()),
        })
    }
    fn browser_body() -> v1::owner_request::Body {
        v1::owner_request::Body::BrowserOrigin(v1::BrowserOriginApprovalBody {
            binding: Some(tab_binding("tb", "m", "actor")),
            tool: Some(v1::BrowserTool::Navigate as i32),
            target_origin: "https://example.com".into(),
            summary: "open docs".into(),
        })
    }
    let body_kinds = [
        (model_body(), NeedsYouKind::ModelApproval),
        (browser_body(), NeedsYouKind::BrowserOrigin),
        (
            v1::owner_request::Body::ActionPrompt(Default::default()),
            NeedsYouKind::ActionPrompt,
        ),
        (
            v1::owner_request::Body::Decision(Default::default()),
            NeedsYouKind::Decision,
        ),
        (
            v1::owner_request::Body::Approval(Default::default()),
            NeedsYouKind::Approval,
        ),
        (
            v1::owner_request::Body::Escalation(Default::default()),
            NeedsYouKind::Escalation,
        ),
        (
            v1::owner_request::Body::Grant(Default::default()),
            NeedsYouKind::Grant,
        ),
        (
            v1::owner_request::Body::FailedCi(Default::default()),
            NeedsYouKind::FailedCi,
        ),
    ];
    let mut view = StoreSnapshot::default();
    assert_eq!(
        StoreSnapshot::needs_you_kind(&v1::OwnerRequest::default()),
        NeedsYouKind::Other
    );
    for (index, (body, kind)) in body_kinds.into_iter().enumerate() {
        let request = v1::OwnerRequest {
            r#ref: r("owner_request", &format!("req-{index}"), 1),
            source_id: format!("src-{index}"),
            body: Some(body),
            ..Default::default()
        };
        assert_eq!(StoreSnapshot::needs_you_kind(&request), kind);
        view.apply_change(Change::OwnerRequest(request));
    }
    view.apply_change(Change::OwnerRequest(v1::OwnerRequest {
        r#ref: r("owner_request", "req-other", 1),
        source_id: "src-other".into(),
        body: None,
        ..Default::default()
    }));
    view.apply_change(Change::OwnerRequest(v1::OwnerRequest {
        r#ref: r("owner_request", "req-resolved", 1),
        source_id: "src-resolved".into(),
        body: Some(model_body()),
        resolution: Some(v1::RequestResolution {
            actor_id: "owner".into(),
            ..Default::default()
        }),
        ..Default::default()
    }));
    let models = view.open_model_approvals();
    assert_eq!(models.len(), 1);
    assert_eq!(
        models[0].0.r#ref.as_ref().unwrap().id,
        "req-0",
        "resolved model approval excluded"
    );
    let browsers = view.open_browser_origin_approvals();
    assert_eq!(browsers.len(), 1);
    assert_eq!(browsers[0].0.r#ref.as_ref().unwrap().id, "req-1");
    assert_eq!(view.open_requests().len(), 8, "resolved excluded");

    let mut policies = StoreSnapshot::default();
    policies
        .apply_model_approval_policy(model_policy("worker", "sonnet", 2))
        .unwrap();
    assert_eq!(
        policies.model_approval_policies[&("worker".to_owned(), "sonnet".to_owned())]
            .policy_revision,
        2
    );
    let before = arc_fingerprint(&policies);
    policies
        .apply_model_approval_policy(model_policy("worker", "sonnet", 1))
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&policies), &[]);
    policies
        .apply_model_approval_policy(model_policy("worker", "sonnet", 2))
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&policies), &[]);
    let mut updated = model_policy("worker", "sonnet", 3);
    updated.require_owner_approval = false;
    policies.apply_model_approval_policy(updated).unwrap();
    assert_untouched(
        &before,
        &arc_fingerprint(&policies),
        &["model_approval_policies"],
    );
    assert!(
        !policies.model_approval_policies[&("worker".to_owned(), "sonnet".to_owned())]
            .require_owner_approval
    );

    let mut invalid = model_policy("", "sonnet", 1);
    assert!(matches!(
        policies.apply_model_approval_policy(invalid.clone()),
        Err(akort_client::ClientError::InvalidArgument(_))
    ));
    invalid = model_policy("worker", "", 1);
    assert!(policies.apply_model_approval_policy(invalid).is_err());
    assert!(
        policies
            .apply_model_approval_policy(model_policy("worker", "other", 0))
            .is_err()
    );
    let mut over_pct = model_policy("worker", "other", 1);
    over_pct.min_remaining_quota_pct = Some(101);
    assert!(policies.apply_model_approval_policy(over_pct).is_err());
    let before = arc_fingerprint(&policies);
    policies
        .apply_model_approval_policy(
            policies.model_approval_policies[&("worker".to_owned(), "sonnet".to_owned())].clone(),
        )
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&policies), &[]);

    policies.apply_change(deleted("model_approval_policy", "worker:sonnet"));
    assert!(policies.model_approval_policies.is_empty());
    policies
        .apply_model_approval_policy(model_policy("worker", "sonnet", 1))
        .unwrap();
    policies.apply_change(deleted("model_approval_policies", "worker/sonnet"));
    assert!(policies.model_approval_policies.is_empty());
}

#[test]
fn wave4_thread_read_grants_and_tab_bindings() {
    use akort_client::{ClientError, StoreSnapshot};

    let mut grants = StoreSnapshot::default();
    let mut revoked = read_grant("g-revoked", "th-1", "agent-a", 1);
    revoked.revoked_at = Some(prost_types::Timestamp::default());
    grants
        .apply_thread_read_grant(read_grant("g-active", "th-1", "agent-a", 1))
        .unwrap();
    grants.apply_thread_read_grant(revoked).unwrap();
    grants
        .apply_thread_read_grant(read_grant("g-other", "th-1", "agent-b", 1))
        .unwrap();
    assert_eq!(grants.active_thread_read_grants("th-1").len(), 2);
    assert_eq!(grants.active_thread_read_grants("missing").len(), 0);
    assert_eq!(grants.thread_read_grants_for_grantee("agent-a").len(), 2);
    assert_eq!(grants.thread_read_grants_for_grantee("agent-b").len(), 1);

    let before = arc_fingerprint(&grants);
    grants
        .apply_thread_read_grant(read_grant("g-active", "th-1", "agent-a", 0))
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&grants), &[]);
    assert!(matches!(
        grants.apply_thread_read_grant(read_grant("g-bad", "", "agent-a", 1)),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        grants.apply_thread_read_grant(read_grant("g-bad", "th-1", "", 1)),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&grants), &[]);

    grants
        .apply_thread_read_grant(read_grant("g-revoked", "th-1", "agent-a", 2))
        .unwrap();
    let live = grants.active_thread_read_grants("th-1");
    assert_eq!(live.len(), 3);

    let before = arc_fingerprint(&grants);
    grants
        .replace_thread_read_grants(vec![read_grant("g-other", "th-1", "agent-b", 1)])
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&grants), &["thread_read_grants"]);
    assert_eq!(grants.thread_read_grants.len(), 1);
    assert!(matches!(
        grants.replace_thread_read_grants(vec![read_grant("g-x", "", "a", 1)]),
        Err(ClientError::InvalidArgument(_))
    ));
    grants.apply_change(deleted("thread_read_grant", "g-other"));
    assert!(grants.thread_read_grants.is_empty());

    let mut tabs = StoreSnapshot::default();
    tabs.apply_tab_binding(tab_binding("tab-1", "m-1", "actor-a"))
        .unwrap();
    tabs.apply_tab_binding(tab_binding("tab-2", "m-1", "actor-b"))
        .unwrap();
    tabs.apply_tab_binding(tab_binding("tab-3", "m-2", "actor-a"))
        .unwrap();
    assert_eq!(tabs.tab_bindings_for_mission("m-1").len(), 2);
    assert_eq!(tabs.tab_bindings_for_actor("actor-a").len(), 2);
    assert_eq!(tabs.tab_bindings_for_mission("missing").len(), 0);

    let before = arc_fingerprint(&tabs);
    tabs.apply_tab_binding(tab_binding("tab-1", "m-1", "actor-a"))
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&tabs), &[]);
    let mut none_attachment = tab_binding("tab-bad", "m-1", "actor-a");
    none_attachment.attachment = None;
    assert!(matches!(
        tabs.apply_tab_binding(none_attachment),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut bad_enum = tab_binding("tab-bad", "m-1", "actor-a");
    bad_enum.external_origin_approval = Some(99);
    assert!(tabs.apply_tab_binding(bad_enum).is_err());
    assert_untouched(&before, &arc_fingerprint(&tabs), &[]);

    let mut updated = tab_binding("tab-2", "m-1", "actor-b");
    updated.origin = "https://example.com".into();
    updated.r#ref.as_mut().unwrap().revision = 2;
    tabs.apply_tab_binding(updated.clone()).unwrap();
    assert_eq!(tabs.tab_bindings["tab-2"].origin, "https://example.com");
    let before = arc_fingerprint(&tabs);
    let mut stale = updated.clone();
    stale.origin = "https://stale.example.com".into();
    stale.r#ref.as_mut().unwrap().revision = 1;
    tabs.apply_tab_binding(stale).unwrap();
    assert_untouched(&before, &arc_fingerprint(&tabs), &[]);
    tabs.apply_change(deleted("tab_binding", "tab-1"));
    assert!(!tabs.tab_bindings.contains_key("tab-1"));
    tabs.apply_change(deleted("tab_bindings", "tab-2"));
    assert!(!tabs.tab_bindings.contains_key("tab-2"));
    tabs.apply_change(deleted("browser_tab_binding", "tab-3"));
    assert!(tabs.tab_bindings.is_empty());
}

#[test]
fn wave4_plan_adoption_design_gate_and_artifact_cleanup() {
    use akort_client::v1::event::Change;
    use akort_client::{ClientError, StoreSnapshot};

    let mut adoptions = StoreSnapshot::default();
    adoptions
        .apply_plan_adoption(plan_adoption("n-1", "agent-a"))
        .unwrap();
    adoptions
        .apply_plan_adoption(plan_adoption("n-2", "agent-a"))
        .unwrap();
    adoptions
        .apply_plan_adoption(plan_adoption("n-3", "agent-b"))
        .unwrap();
    assert_eq!(adoptions.plan_adoption("n-1").unwrap().agent_id, "agent-a");
    assert_eq!(adoptions.adoptions_for_agent("agent-a").len(), 2);
    assert_eq!(adoptions.adoptions_for_agent("agent-b").len(), 1);
    assert!(adoptions.plan_adoption("missing").is_none());

    let before = arc_fingerprint(&adoptions);
    assert!(matches!(
        adoptions.apply_plan_adoption(v1::PlanAdoption {
            node_id: String::new(),
            agent_id: "agent-a".into(),
            ..Default::default()
        }),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        adoptions.apply_plan_adoption(v1::PlanAdoption {
            node_id: "n-bad".into(),
            agent_id: "agent-a".into(),
            adopted_at_sha: "not-a-sha".into(),
            ..Default::default()
        }),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&adoptions), &[]);
    adoptions
        .apply_plan_adoption(plan_adoption("n-1", "agent-c"))
        .unwrap();
    assert_eq!(adoptions.plan_adoption("n-1").unwrap().agent_id, "agent-c");
    adoptions.apply_change(deleted("plan_adoption", "n-3"));
    assert!(adoptions.plan_adoption("n-3").is_none());

    let mut designs = StoreSnapshot::default();
    let artifact = design_artifact("n-1@1", "n-1", 1);
    let gate = design_gate("n-1", Some(artifact.clone()));
    designs.apply_design_gate(gate.clone()).unwrap();
    assert_eq!(designs.design_gate("n-1"), Some(&gate));
    assert_eq!(designs.design_artifact("n-1@1"), Some(&artifact));
    assert_eq!(designs.design_artifacts_for_node("n-1"), vec![&artifact]);
    assert!(matches!(
        artifact.source,
        Some(v1::design_artifact::Source::Path(_))
    ));
    assert!(
        akort_client::estimate_design_artifact_row_bytes(&artifact)
            <= akort_client::MAX_DESIGN_ARTIFACT_ROW_BYTES
    );

    let rev2 = design_artifact("n-1@2", "n-1", 2);
    let rev1b = design_artifact("n-1@1b", "n-1", 1);
    designs.apply_design_artifact(rev2.clone()).unwrap();
    designs.apply_design_artifact(rev1b.clone()).unwrap();
    let ordered: Vec<&str> = designs
        .design_artifacts_for_node("n-1")
        .iter()
        .map(|a| a.r#ref.as_ref().unwrap().id.as_str())
        .collect();
    assert_eq!(ordered, ["n-1@1", "n-1@1b", "n-1@2"]);

    let before = arc_fingerprint(&designs);
    let mut bad_suffix = artifact.clone();
    bad_suffix.r#ref = r("design_artifact", "bad-suffix", 1);
    bad_suffix.node_id = "bad".into();
    bad_suffix.source = Some(v1::design_artifact::Source::Path(
        "ui/flow.akort.json".into(),
    ));
    assert!(matches!(
        designs.apply_design_gate(design_gate("bad", Some(bad_suffix))),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut bad_digest = artifact.clone();
    bad_digest.content_digest = "zz".into();
    bad_digest.node_id = "bad".into();
    assert!(matches!(
        designs.apply_design_gate(design_gate("bad", Some(bad_digest))),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut bad_reason = design_gate("bad", None);
    bad_reason.reason = Some("r".repeat(akort_proto::MAX_DESIGN_WAIVER_REASON_BYTES + 1));
    assert!(matches!(
        designs.apply_design_gate(bad_reason),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut oversized_gate = design_gate("bad", Some(artifact.clone()));
    oversized_gate.target.as_mut().unwrap().node_id = Some("x".repeat(4_096));
    assert!(matches!(
        designs.apply_design_gate(oversized_gate),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&designs), &[]);

    let before = arc_fingerprint(&designs);
    designs.apply_design_gate(gate.clone()).unwrap();
    assert_untouched(&before, &arc_fingerprint(&designs), &[]);

    let mut waived = gate.clone();
    waived.state = Some(v1::DesignGateState::Waived as i32);
    waived.decided_by = Some("owner".into());
    waived.reason = Some("ok".into());
    designs.apply_design_gate(waived.clone()).unwrap();
    assert_eq!(designs.design_gate("n-1"), Some(&waived));

    let mut gate_by_artifact = design_gate("ignored", Some(design_artifact("n-2@1", "n-2", 1)));
    gate_by_artifact.target = None;
    designs.apply_design_gate(gate_by_artifact.clone()).unwrap();
    assert_eq!(designs.design_gate("n-2"), Some(&gate_by_artifact));

    let before = arc_fingerprint(&designs);
    designs
        .apply_design_artifact(design_artifact("n-1@2", "n-1", 1))
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&designs), &[]);
    designs
        .apply_design_artifact(design_artifact("n-1@2", "n-1", 3))
        .unwrap();
    assert_eq!(
        designs.design_artifact("n-1@2").unwrap().revision,
        3,
        "artifact revision advances"
    );

    let mut combined = StoreSnapshot::default();
    combined.apply_change(Change::PlanNode(v1::PlanNode {
        id: "n-1".into(),
        revision: 1,
        ..Default::default()
    }));
    Arc::make_mut(&mut combined.lane_gates).insert(
        "n-1".into(),
        v1::LaneGate {
            eligible: true,
            ..Default::default()
        },
    );
    combined
        .apply_plan_adoption(plan_adoption("n-1", "agent-a"))
        .unwrap();
    combined
        .apply_design_gate(design_gate("n-1", Some(design_artifact("n-1@1", "n-1", 1))))
        .unwrap();
    combined
        .apply_design_artifact(design_artifact("n-1@2", "n-1", 2))
        .unwrap();
    let artifacts_before = combined.design_artifacts.clone();
    combined.apply_change(deleted("plan_node", "n-1"));
    assert!(combined.plan_nodes.is_empty());
    assert!(combined.lane_gates.is_empty());
    assert!(combined.plan_adoptions.is_empty());
    assert!(combined.design_gates.is_empty());
    assert!(
        Arc::ptr_eq(&artifacts_before, &combined.design_artifacts),
        "artifact rows are keyed independently and stay untouched by plan_node delete"
    );
    assert_eq!(combined.design_artifacts.len(), 2);
    combined.apply_change(deleted("design_artifact", "n-1@1"));
    assert_eq!(combined.design_artifacts.len(), 1);
    combined.apply_change(deleted("design_artifacts", "n-1@2"));
    assert!(combined.design_artifacts.is_empty());
    assert!(combined.stale.is_empty());
}
