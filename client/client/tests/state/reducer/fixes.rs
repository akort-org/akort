use super::*;

#[test]
fn fix_f713_replace_never_regresses_a_newer_cached_row() {
    use akort_client::StoreSnapshot;

    let mut view = StoreSnapshot::default();
    view.apply_account_source(account_source("a", "claude", 5, 0))
        .unwrap();
    view.replace_account_sources(vec![
        account_source("a", "claude", 2, 7),
        account_source("b", "claude", 1, 0),
    ])
    .unwrap();
    assert_eq!(
        view.account_sources["a"].generation, 5,
        "older listing ignored"
    );
    assert_eq!(view.account_sources.len(), 2);

    view.apply_tab_binding(tab_binding("t", "m", "actor"))
        .unwrap();
    let mut newer_tab = tab_binding("t", "m", "actor");
    newer_tab.r#ref.as_mut().unwrap().revision = 5;
    view.apply_tab_binding(newer_tab).unwrap();
    view.replace_tab_bindings(vec![tab_binding("t", "m", "actor")])
        .unwrap();
    assert_eq!(view.tab_bindings["t"].r#ref.as_ref().unwrap().revision, 5);

    view.apply_thread_read_grant(read_grant("g", "th", "agent", 5))
        .unwrap();
    let mut newer_grant = read_grant("g", "th", "agent", 5);
    newer_grant.granted_by = "newer".into();
    view.apply_thread_read_grant(newer_grant.clone()).unwrap();
    view.replace_thread_read_grants(vec![read_grant("g", "th", "agent", 1)])
        .unwrap();
    assert_eq!(view.thread_read_grants["g"].granted_by, "newer");

    view.apply_import_manifest(import_manifest("im")).unwrap();
    let mut newer_manifest = import_manifest("im");
    newer_manifest.r#ref.as_mut().unwrap().revision = 5;
    newer_manifest.item_count = 9;
    view.apply_import_manifest(newer_manifest).unwrap();
    view.replace_import_manifests(vec![import_manifest("im")])
        .unwrap();
    assert_eq!(view.import_manifests["im"].item_count, 9);

    view.apply_pr_guide_entry(guide_entry("ge", "pr", 0))
        .unwrap();
    let mut newer_guide = guide_entry("ge", "pr", 0);
    newer_guide.r#ref.as_mut().unwrap().revision = 5;
    newer_guide.title = "newer".into();
    view.apply_pr_guide_entry(newer_guide).unwrap();
    view.replace_pr_guide("pr", vec![guide_entry("ge", "pr", 0)])
        .unwrap();
    assert_eq!(view.pr_guides["ge"].title, "newer");

    let mut import_view = StoreSnapshot::default();
    import_view
        .apply_import_item(import_item("ii", "im"))
        .unwrap();
    let mut newer_item = import_item("ii", "im");
    newer_item.r#ref.as_mut().unwrap().revision = 5;
    newer_item.source_path = "docs/newer.md".into();
    import_view.apply_import_item(newer_item).unwrap();
    import_view
        .replace_import_items_for_manifest("im", vec![import_item("ii", "im")])
        .unwrap();
    assert_eq!(import_view.import_items["ii"].source_path, "docs/newer.md");
}

#[test]
fn fix_f716_entry_row_bytes_counts_test_id_vec_headers() {
    use akort_client::{
        ClientError, MAX_PR_GUIDE_ENTRY_ROW_BYTES, StoreSnapshot, estimate_pr_guide_entry_row_bytes,
    };

    let witness = v1::RedBeforeGreen {
        test_command: "c".into(),
        test_ids: vec!["t".into(); 5_000],
        red_at_sha: "a".repeat(40),
        red_exit_code: 1,
        red_output_digest: "d".repeat(64),
        red_excerpt: String::new(),
        green_at_sha: "b".repeat(40),
        green_exit_code: 0,
        green_output_digest: "d".repeat(64),
        green_excerpt: String::new(),
    };
    let json_len =
        2 + witness.test_ids.iter().map(|t| t.len() + 2).sum::<usize>() + witness.test_ids.len()
            - 1;
    assert!(
        json_len < akort_proto::MAX_TEST_IDS_JSON_BYTES,
        "raw JSON fits under the wire cap"
    );
    akort_proto::validate_red_before_green(&witness).unwrap();
    let headers = witness.test_ids.len() * std::mem::size_of::<String>();
    assert!(
        headers > MAX_PR_GUIDE_ENTRY_ROW_BYTES,
        "Vec<String> headers alone exceed the row budget (headers={headers})"
    );
    let entry = v1::GuideEntry {
        r#ref: r("guide_entry", "e", 1),
        pr_id: "pr".into(),
        title: "Witness".into(),
        red_before_green: Some(witness),
        ..Default::default()
    };
    assert!(
        estimate_pr_guide_entry_row_bytes(&entry) > MAX_PR_GUIDE_ENTRY_ROW_BYTES,
        "high-cardinality test_ids push the estimate over the row budget"
    );
    let mut view = StoreSnapshot::default();
    assert!(matches!(
        view.apply_pr_guide_entry(entry.clone()),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(view.pr_guides.is_empty());

    let mut fit = entry;
    fit.r#ref = r("guide_entry", "fit", 1);
    fit.red_before_green.as_mut().unwrap().test_ids = vec!["t".into(); 3];
    assert!(estimate_pr_guide_entry_row_bytes(&fit) <= MAX_PR_GUIDE_ENTRY_ROW_BYTES);
    view.apply_pr_guide_entry(fit).unwrap();
}

#[test]
fn fix_f716_approval_requests_validated_budgeted_and_capped() {
    use akort_client::v1::event::Change;
    use akort_client::{
        ClientError, MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES, MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES,
        MAX_REQUESTS_RESIDENCY, StoreSnapshot, estimate_owner_request_row_bytes,
    };

    let binding = || v1::ModelApprovalBinding {
        route_spec: "claude/opus".into(),
        selected_model: "opus".into(),
        reasoning_effort: "high".into(),
        account_id: "acct".into(),
        account_generation: 1,
        policy_revision: 1,
        role_key: "role".into(),
    };
    let model_request = |id: &str| v1::OwnerRequest {
        r#ref: r("owner_request", id, 1),
        body: Some(v1::owner_request::Body::ModelApproval(
            v1::ModelApprovalBody {
                role_key: "role".into(),
                primary_model: "opus".into(),
                binding: Some(binding()),
            },
        )),
        ..Default::default()
    };
    let browser_request = |id: &str| v1::OwnerRequest {
        r#ref: r("owner_request", id, 1),
        body: Some(v1::owner_request::Body::BrowserOrigin(
            v1::BrowserOriginApprovalBody {
                binding: Some(tab_binding("tb", "m", "actor")),
                tool: Some(v1::BrowserTool::Navigate as i32),
                target_origin: "https://example.com".into(),
                summary: "open docs".into(),
            },
        )),
        ..Default::default()
    };
    assert!(
        estimate_owner_request_row_bytes(&model_request("ok"))
            <= MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES
    );
    assert!(
        estimate_owner_request_row_bytes(&browser_request("ok"))
            <= MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES
    );

    let mut oversized_model = model_request("big-m");
    if let Some(v1::owner_request::Body::ModelApproval(body)) = oversized_model.body.as_mut() {
        body.role_key = "r".repeat(MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES);
    }
    let mut oversized_browser = browser_request("big-b");
    if let Some(v1::owner_request::Body::BrowserOrigin(body)) = oversized_browser.body.as_mut() {
        body.summary = "s".repeat(MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES);
    }
    let mut unbound = model_request("unbound");
    if let Some(v1::owner_request::Body::ModelApproval(body)) = unbound.body.as_mut() {
        body.binding = None;
    }
    let mut bad_tool = browser_request("bad-tool");
    if let Some(v1::owner_request::Body::BrowserOrigin(body)) = bad_tool.body.as_mut() {
        body.tool = Some(999);
    }
    let mut bad_enum = browser_request("bad-enum");
    if let Some(v1::owner_request::Body::BrowserOrigin(body)) = bad_enum.body.as_mut() {
        let mut tab = tab_binding("tb", "m", "actor");
        tab.attachment = Some(999);
        body.binding = Some(tab);
    }
    let mut bad_origin = browser_request("bad-origin");
    if let Some(v1::owner_request::Body::BrowserOrigin(body)) = bad_origin.body.as_mut() {
        body.target_origin.clear();
    }

    let mut view = StoreSnapshot::default();
    let before = view.requests.clone();
    for (n, request) in [
        oversized_model,
        oversized_browser,
        unbound,
        bad_tool,
        bad_enum,
        bad_origin,
    ]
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

    view.apply_change(Change::OwnerRequest(model_request("ok-m")));
    view.apply_change(Change::OwnerRequest(browser_request("ok-b")));
    assert_eq!(view.open_model_approvals().len(), 1);
    assert_eq!(view.open_browser_origin_approvals().len(), 1);

    let mut capped = StoreSnapshot::default();
    for i in 0..MAX_REQUESTS_RESIDENCY {
        let mut request = v1::OwnerRequest {
            r#ref: r("owner_request", &format!("r{i:05}"), 1),
            ..Default::default()
        };
        if i == 10 {
            request.resolution = Some(Default::default());
        }
        capped.apply_change(Change::OwnerRequest(request));
    }
    capped.apply_change(Change::OwnerRequest(model_request("z")));
    assert_eq!(capped.requests.len(), MAX_REQUESTS_RESIDENCY);
    assert!(
        !capped.requests.contains_key("r00010"),
        "resolved request is evicted before open ones"
    );
    assert!(capped.requests.contains_key("r00000"));
    capped.apply_change(Change::OwnerRequest(model_request("zz")));
    assert_eq!(capped.requests.len(), MAX_REQUESTS_RESIDENCY + 1);
    assert!(capped.requests.contains_key("r00000"));
    assert!(capped.requests.contains_key("z"));
    assert!(capped.requests.contains_key("zz"));
}

#[test]
fn fix_f717_keyless_missing_enums_refused_without_touching_arcs() {
    use akort_client::v1::event::Change;
    use akort_client::{ClientError, StoreSnapshot};

    let mut view = StoreSnapshot::default();
    let baseline = arc_fingerprint(&view);

    let mut keyless = tab_binding("x", "m", "actor");
    keyless.r#ref = None;
    assert!(matches!(
        view.apply_tab_binding(keyless.clone()),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&baseline, &arc_fingerprint(&view), &[]);
    assert!(matches!(
        view.replace_tab_bindings(vec![keyless]),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&baseline, &arc_fingerprint(&view), &[]);
    let mut empty_id = tab_binding("x", "m", "actor");
    empty_id.r#ref.as_mut().unwrap().id.clear();
    assert!(matches!(
        view.apply_tab_binding(empty_id),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&baseline, &arc_fingerprint(&view), &[]);

    let mut empty_version = update_status();
    empty_version.current_version.clear();
    assert!(matches!(
        view.apply_update_status(empty_version),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut empty_title = guide_entry("g", "pr", 0);
    empty_title.title.clear();
    assert!(matches!(
        view.apply_pr_guide_entry(empty_title),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut empty_path = import_item("ii", "im");
    empty_path.source_path.clear();
    assert!(matches!(
        view.apply_import_item(empty_path),
        Err(ClientError::InvalidArgument(_))
    ));
    let mut missing_role = v1::OwnerRequest {
        r#ref: r("owner_request", "req", 1),
        body: Some(v1::owner_request::Body::ModelApproval(
            v1::ModelApprovalBody {
                role_key: String::new(),
                primary_model: "opus".into(),
                binding: Some(v1::ModelApprovalBinding {
                    route_spec: "claude/opus".into(),
                    selected_model: "opus".into(),
                    reasoning_effort: "high".into(),
                    account_id: "acct".into(),
                    account_generation: 1,
                    policy_revision: 1,
                    role_key: "role".into(),
                }),
            },
        )),
        ..Default::default()
    };
    assert!(matches!(
        view.try_apply_change(Change::OwnerRequest(missing_role.clone())),
        Err(ClientError::InvalidArgument(_))
    ));
    missing_role.body = Some(v1::owner_request::Body::BrowserOrigin(
        v1::BrowserOriginApprovalBody {
            binding: Some(tab_binding("tb", "m", "actor")),
            tool: Some(999),
            target_origin: "https://example.com".into(),
            summary: String::new(),
        },
    ));
    assert!(matches!(
        view.try_apply_change(Change::OwnerRequest(missing_role)),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_eq!(view.rejected_malformed_events, 2);
    assert_untouched(&baseline, &arc_fingerprint(&view), &["stale"]);

    let mut bad_tab = tab_binding("t", "m", "actor");
    bad_tab.external_origin_approval = Some(999);
    let mut bad_grant = read_grant("g", "th", "agent", 1);
    bad_grant.grantee_kind = Some(999);
    let mut bad_manifest = import_manifest("im");
    bad_manifest.status = Some(999);
    let mut bad_item = import_item("ii", "im");
    bad_item.disposition = Some(999);
    let mut bad_gate = design_gate("n", None);
    bad_gate.state = Some(999);
    let mut bad_phase = update_status();
    bad_phase.phase = Some(999);
    let mut bad_channel = update_status();
    if let Some(policy) = bad_channel.policy.as_mut() {
        policy.channel = Some(999);
    }
    let mut bad_target = update_status();
    bad_target.pending_target = Some(999);
    let before = arc_fingerprint(&view);
    for result in [
        view.apply_tab_binding(bad_tab).map(|_| ()),
        view.apply_thread_read_grant(bad_grant).map(|_| ()),
        view.apply_import_manifest(bad_manifest).map(|_| ()),
        view.apply_import_item(bad_item).map(|_| ()),
        view.apply_design_gate(bad_gate).map(|_| ()),
        view.apply_update_status(bad_phase).map(|_| ()),
        view.apply_update_status(bad_channel).map(|_| ()),
        view.apply_update_status(bad_target).map(|_| ()),
    ] {
        assert!(matches!(result, Err(ClientError::InvalidArgument(_))));
    }
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
}

#[test]
fn fix_f718_identical_deltas_and_stale_rows_leave_arcs_and_lane_gates() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::event::Change;

    let mut view = StoreSnapshot::default();
    let item = v1::TranscriptItem {
        r#ref: r("transcript_item", "ti", 1),
        thread_id: "th".into(),
        ..Default::default()
    };
    view.apply_change(Change::TranscriptItem(item.clone()));
    let before = arc_fingerprint(&view);
    view.apply_change(Change::TranscriptItem(item));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);

    let node = v1::PlanNode {
        id: "n".into(),
        revision: 2,
        ..Default::default()
    };
    view.apply_change(Change::PlanNode(node.clone()));
    Arc::make_mut(&mut view.lane_gates).insert("n".into(), Default::default());
    let (nodes, gates) = (view.plan_nodes.clone(), view.lane_gates.clone());
    view.apply_change(Change::PlanNode(node.clone()));
    view.apply_change(Change::PlanNode(v1::PlanNode {
        revision: 1,
        title: Some("stale".into()),
        ..node.clone()
    }));
    assert!(Arc::ptr_eq(&nodes, &view.plan_nodes));
    assert!(Arc::ptr_eq(&gates, &view.lane_gates));
    assert!(view.lane_gates.contains_key("n"));

    let finding = v1::Finding {
        r#ref: r("finding", "f", 1),
        lane_id: "n".into(),
        ..Default::default()
    };
    view.apply_change(Change::Finding(finding.clone()));
    Arc::make_mut(&mut view.lane_gates).insert("n".into(), Default::default());
    let gates = view.lane_gates.clone();
    let findings = view.findings.clone();
    view.apply_change(Change::Finding(finding.clone()));
    view.apply_change(Change::Finding(v1::Finding {
        r#ref: r("finding", "f", 0),
        lane_id: "n".into(),
        ..finding
    }));
    assert!(Arc::ptr_eq(&findings, &view.findings));
    assert!(Arc::ptr_eq(&gates, &view.lane_gates));
    assert!(view.lane_gates.contains_key("n"));

    let pr = v1::PullRequest {
        r#ref: r("pull_request", "p", 1),
        lane_id: "n".into(),
        ..Default::default()
    };
    view.apply_change(Change::PullRequest(pr.clone()));
    Arc::make_mut(&mut view.lane_gates).insert("n".into(), Default::default());
    let gates = view.lane_gates.clone();
    let prs = view.prs.clone();
    view.apply_change(Change::PullRequest(pr.clone()));
    view.apply_change(Change::PullRequest(v1::PullRequest {
        r#ref: r("pull_request", "p", 0),
        lane_id: "n".into(),
        ..pr
    }));
    assert!(Arc::ptr_eq(&prs, &view.prs));
    assert!(Arc::ptr_eq(&gates, &view.lane_gates));

    let mut imports = StoreSnapshot::default();
    imports
        .apply_import_manifest(import_manifest("im-1"))
        .unwrap();
    imports
        .apply_import_manifest(import_manifest("im-2"))
        .unwrap();
    imports
        .apply_import_item(import_item("ii-1", "im-1"))
        .unwrap();
    imports
        .apply_import_item(import_item("ii-2", "im-2"))
        .unwrap();
    let items = imports.import_items.clone();
    imports.apply_change(deleted("import_manifest", "im-1"));
    assert!(!Arc::ptr_eq(&items, &imports.import_items));
    assert!(imports.import_manifests.contains_key("im-2"));
    assert!(!imports.import_manifests.contains_key("im-1"));
    assert!(imports.import_items.contains_key("ii-2"));
    assert!(!imports.import_items.contains_key("ii-1"));
    assert_eq!(imports.import_items.len(), 1);
}

#[test]
fn fix_f722_per_pr_and_global_guide_staleness() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::event::Change;

    let mut guides = StoreSnapshot::default();
    guides
        .apply_pr_guide_entry(guide_entry("g1", "pr-1", 0))
        .unwrap();
    guides
        .apply_pr_guide_entry(guide_entry("g2", "pr-2", 0))
        .unwrap();
    guides
        .try_apply_change(Change::Invalidated(v1::Ref {
            kind: "guides".into(),
            id: "guide-pr-1-0000".into(),
            ..Default::default()
        }))
        .unwrap();
    assert!(guides.is_pr_guide_stale("pr-1"));
    assert!(!guides.is_pr_guide_stale("pr-2"));
    assert!(!guides.stale.contains("guides"));

    guides
        .replace_pr_guide("pr-1", vec![guide_entry("g1", "pr-1", 0)])
        .unwrap();
    assert!(!guides.is_pr_guide_stale("pr-1"));
    assert!(!guides.is_pr_guide_stale("pr-2"), "other PRs stay unstale");
    assert!(!guides.stale.contains("guides"));

    guides
        .try_apply_change(Change::Invalidated(v1::Ref {
            kind: "guides".into(),
            id: "guide-pr-2-0000".into(),
            ..Default::default()
        }))
        .unwrap();
    guides
        .replace_pr_guide("pr-1", vec![guide_entry("g1", "pr-1", 0)])
        .unwrap();
    assert!(
        guides.is_pr_guide_stale("pr-2"),
        "pr-2 staleness survives pr-1 refresh"
    );

    guides
        .try_apply_change(Change::Invalidated(v1::Ref {
            kind: "guides".into(),
            id: String::new(),
            ..Default::default()
        }))
        .unwrap();
    assert!(guides.is_pr_guide_stale("pr-1"));
    assert!(guides.is_pr_guide_stale("pr-2"));
    assert!(guides.stale.contains("guides"));
    guides
        .replace_pr_guide("pr-1", vec![guide_entry("g1", "pr-1", 0)])
        .unwrap();
    assert!(guides.stale.contains("guides"));
    assert!(guides.is_pr_guide_stale("pr-1"));
    assert!(guides.is_pr_guide_stale("pr-2"));
}

#[test]
fn fix_f723_account_source_status_joins_only_exact_harness_and_id() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::event::Change;

    let mut view = StoreSnapshot::default();
    view.apply_account_source(account_source("a", "claude", 1, 0))
        .unwrap();
    assert_eq!(view.account_source_status("a").unwrap().in_cooldown, None);

    view.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "upstream-a", 1),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    let status = view.account_source_status("a").unwrap();
    assert!(
        status.account.is_none(),
        "unqualified upstream identity does not join"
    );
    assert_eq!(status.in_cooldown, None);

    view.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "a", 1),
        harness_key: "codex".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    let status = view.account_source_status("a").unwrap();
    assert!(
        status.account.is_none(),
        "mismatched harness_key does not join"
    );
    assert_eq!(status.in_cooldown, None);

    view.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "a", 2),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
        ..Default::default()
    }));
    assert_eq!(
        view.account_source_status("a").unwrap().in_cooldown,
        Some(false)
    );

    view.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "claude:upstream-a", 1),
        harness_key: "claude".into(),
        pending_status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    let status = view.account_source_status("a").unwrap();
    assert_eq!(
        status.account.unwrap().r#ref.as_ref().unwrap().id,
        "a",
        "exact source_id beats scoped account key"
    );
    assert_eq!(status.in_cooldown, Some(false));

    let mut scoped = StoreSnapshot::default();
    scoped
        .apply_account_source(account_source("b", "claude", 1, 0))
        .unwrap();
    scoped.apply_change(Change::Account(v1::Account {
        r#ref: r("account", "claude:upstream-b", 1),
        harness_key: "claude".into(),
        status: Some(v1::AccountLifecycleStatus::AccountStatusCooldown as i32),
        ..Default::default()
    }));
    let status = scoped.account_source_status("b").unwrap();
    assert!(status.account.is_some());
    assert_eq!(status.in_cooldown, Some(true));
}

#[test]
fn fix_f727_decision_only_design_artifact_is_admitted_with_gate_revision() {
    use akort_client::{ClientError, StoreSnapshot};

    for state in [v1::DesignGateState::Waived, v1::DesignGateState::Revise] {
        let mut view = StoreSnapshot::default();
        let carrier = v1::DesignArtifact {
            r#ref: r("design_artifact", "n@3", 3),
            node_id: "n".into(),
            source: None,
            content_digest: String::new(),
            revision: 3,
            ..Default::default()
        };
        let mut gate = design_gate("n", Some(carrier.clone()));
        gate.state = Some(state as i32);
        view.apply_design_gate(gate.clone()).unwrap();
        let stored = view.design_gate("n").expect("gate admitted");
        assert_eq!(stored, &gate);
        assert_eq!(stored.artifact.as_ref().unwrap().revision, 3);
        assert!(
            view.design_artifacts.is_empty(),
            "sourceless carrier never caches as a design artifact"
        );
        assert!(matches!(
            view.apply_design_artifact(carrier),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(view.design_artifacts.is_empty());
    }

    let mut pending = StoreSnapshot::default();
    let pending_carrier = v1::DesignArtifact {
        r#ref: r("design_artifact", "n@3", 3),
        node_id: "n".into(),
        source: None,
        content_digest: String::new(),
        revision: 3,
        ..Default::default()
    };
    assert!(matches!(
        pending.apply_design_gate(design_gate("n", Some(pending_carrier))),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(pending.design_gates.is_empty() && pending.design_artifacts.is_empty());
}

#[test]
fn fix_f728_model_approval_without_primary_model_is_admitted_and_opened() {
    use akort_client::StoreSnapshot;
    use akort_client::v1::event::Change;

    let valid = v1::ModelApprovalBinding {
        route_spec: "claude/opus".into(),
        selected_model: "opus".into(),
        reasoning_effort: "high".into(),
        account_id: "acct".into(),
        account_generation: 1,
        policy_revision: 1,
        role_key: "implementer".into(),
    };
    let request = v1::OwnerRequest {
        r#ref: r("owner_request", "req-model", 1),
        source_id: "src-impl".into(),
        body: Some(v1::owner_request::Body::ModelApproval(
            v1::ModelApprovalBody {
                role_key: "implementer".into(),
                primary_model: String::new(),
                binding: Some(valid),
            },
        )),
        ..Default::default()
    };
    let mut view = StoreSnapshot::default();
    view.try_apply_change(Change::OwnerRequest(request))
        .unwrap();
    let open = view.open_model_approvals();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].0.r#ref.as_ref().unwrap().id, "req-model");
    assert_eq!(open[0].1.role_key, "implementer");
    assert!(open[0].1.primary_model.is_empty());
    assert_eq!(view.rejected_malformed_events, 0);
}

#[test]
fn fix_f716_reserved_test_id_capacity_is_budgeted_and_rejected() {
    use akort_client::{
        ClientError, MAX_PR_GUIDE_ENTRY_ROW_BYTES, StoreSnapshot, estimate_pr_guide_entry_row_bytes,
    };

    let witness = |ids: Vec<String>| v1::RedBeforeGreen {
        test_command: "cargo test".into(),
        test_ids: ids,
        red_at_sha: "a".repeat(40),
        red_exit_code: 1,
        red_output_digest: "d".repeat(64),
        red_excerpt: String::new(),
        green_at_sha: "b".repeat(40),
        green_exit_code: 0,
        green_output_digest: "d".repeat(64),
        green_excerpt: String::new(),
    };
    for ids in [Vec::with_capacity(5_000), {
        let mut ids = Vec::with_capacity(5_000);
        ids.push("t".into());
        ids
    }] {
        let entry = v1::GuideEntry {
            r#ref: r("guide_entry", "e", 1),
            pr_id: "pr".into(),
            title: "Witness".into(),
            red_before_green: Some(witness(ids)),
            ..Default::default()
        };
        assert!(
            estimate_pr_guide_entry_row_bytes(&entry) > MAX_PR_GUIDE_ENTRY_ROW_BYTES,
            "reserved Vec<String> capacity alone exceeds the row budget"
        );
        let mut view = StoreSnapshot::default();
        assert!(matches!(
            view.apply_pr_guide_entry(entry),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(view.pr_guides.is_empty());
    }
}

#[test]
fn fix_f717_missing_grantee_kind_is_refused_without_touching_grants() {
    use akort_client::{ClientError, StoreSnapshot};

    let mut view = StoreSnapshot::default();
    view.apply_thread_read_grant(read_grant("g-ok", "th", "agent", 1))
        .unwrap();
    let before = arc_fingerprint(&view);
    let mut missing = read_grant("g-missing", "th", "agent", 1);
    missing.grantee_kind = None;
    assert!(matches!(
        view.apply_thread_read_grant(missing),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    assert_eq!(view.thread_read_grants.len(), 1);
    assert!(view.thread_read_grants.contains_key("g-ok"));
}

#[test]
fn fix_f718_manifest_cascade_and_request_eviction_keep_siblings_and_resolved_order() {
    use akort_client::v1::event::Change;
    use akort_client::{MAX_REQUESTS_RESIDENCY, StoreSnapshot};

    let mut imports = StoreSnapshot::default();
    for manifest in ["m1", "m2"] {
        imports
            .apply_import_manifest(import_manifest(manifest))
            .unwrap();
    }
    for (item, manifest) in [
        ("m1-a", "m1"),
        ("m1-b", "m1"),
        ("m2-a", "m2"),
        ("m2-b", "m2"),
    ] {
        imports
            .apply_import_item(import_item(item, manifest))
            .unwrap();
    }
    let manifests = imports.import_manifests.clone();
    let m2_before = imports
        .import_items_for_manifest("m2")
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    imports.apply_change(deleted("import_manifest", "m1"));
    assert!(!Arc::ptr_eq(&manifests, &imports.import_manifests));
    assert!(imports.import_manifests.contains_key("m2"));
    assert!(!imports.import_manifests.contains_key("m1"));
    assert_eq!(
        imports.import_items_for_manifest("m1").len(),
        0,
        "m1's indexed children are removed"
    );
    let m2_after = imports
        .import_items_for_manifest("m2")
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(m2_after, m2_before, "m2's items survive intact");
    assert_eq!(imports.import_items.len(), 2);
    assert!(imports.import_items.contains_key("m2-a"));
    assert!(imports.import_items.contains_key("m2-b"));
    assert!(!imports.import_items.contains_key("m1-a"));
    assert!(!imports.import_items.contains_key("m1-b"));

    let mut requests = StoreSnapshot::default();
    let request = |id: &str, resolved: bool| v1::OwnerRequest {
        r#ref: r("owner_request", id, 1),
        resolution: resolved.then(Default::default),
        ..Default::default()
    };
    for i in 0..MAX_REQUESTS_RESIDENCY {
        requests.apply_change(Change::OwnerRequest(request(
            &format!("r{i:05}"),
            i % 100 == 50,
        )));
    }
    requests.apply_change(Change::OwnerRequest(request("z0", true)));
    assert_eq!(requests.requests.len(), MAX_REQUESTS_RESIDENCY);
    assert!(
        !requests.requests.contains_key("r00050"),
        "lowest resolved request is evicted before open ones"
    );
    assert!(requests.requests.contains_key("r00000"));
    assert!(requests.requests.contains_key("z0"));
    requests.apply_change(Change::OwnerRequest(request("z1", false)));
    assert_eq!(requests.requests.len(), MAX_REQUESTS_RESIDENCY);
    assert!(!requests.requests.contains_key("r00150"));
    assert!(requests.requests.contains_key("z0"));
    assert!(requests.requests.contains_key("z1"));
}
