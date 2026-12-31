use super::*;

#[test]
fn wave4_every_row_budget_and_residency_cap_is_enforced() {
    use akort_client::v1::event::Change;
    use akort_client::*;

    let mut source = v1::AccountSource {
        r#ref: r("account_source", "max", 1),
        kind: Some(v1::AccountSourceKind::Custom as i32),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        harness_key: "claude".into(),
        label: String::new(),
        priority: 0,
        enabled: true,
        base_url: Some(format!(
            "https://a.example.com/{}",
            "a".repeat(akort_proto::MAX_ACCOUNT_BASE_URL_BYTES - "https://a.example.com/".len())
        )),
        secret_ref: Some(format!(
            "vault:{}",
            "k".repeat(akort_proto::MAX_SECRET_REF_BYTES - 6)
        )),
        upstream_identity: "u".repeat(akort_proto::MAX_PROVIDER_ACCOUNT_ID_BYTES),
        home_path: None,
        generation: 1,
        ..Default::default()
    };
    let base = estimate_account_source_row_bytes(&source);
    source.label = "l".repeat(MAX_ACCOUNT_SOURCE_ROW_BYTES - base);
    assert_eq!(
        estimate_account_source_row_bytes(&source),
        MAX_ACCOUNT_SOURCE_ROW_BYTES
    );

    let mut policy = v1::ModelApprovalPolicy {
        role_key: "r".into(),
        model_key: "m".into(),
        require_owner_approval: true,
        min_remaining_quota_pct: Some(akort_proto::MAX_QUOTA_PCT),
        policy_revision: 1,
    };
    let base = estimate_model_approval_policy_row_bytes(&policy);
    policy.role_key = "r".repeat(MAX_MODEL_APPROVAL_POLICY_ROW_BYTES - base + 1);
    assert_eq!(
        estimate_model_approval_policy_row_bytes(&policy),
        MAX_MODEL_APPROVAL_POLICY_ROW_BYTES
    );

    let max_origin = format!(
        "https://{}.{}.{}.{}.test",
        "a".repeat(60),
        "a".repeat(60),
        "a".repeat(60),
        "a".repeat(60)
    );
    let mut binding = v1::BrowserTabBinding {
        r#ref: r("tab_binding", "max", 1),
        actor_id: "a".into(),
        mission_id: "m".into(),
        profile_id: "p".into(),
        tab_id: "t".into(),
        frame_id: "f".into(),
        document_id: "d".into(),
        origin: max_origin,
        attachment: Some(v1::BrowserTabAttachment::UserAttached as i32),
        external_origin_approval: Some(v1::ExternalOriginApproval::Pending as i32),
    };
    let base = estimate_tab_binding_row_bytes(&binding);
    binding.actor_id = format!("a{}", "a".repeat(MAX_TAB_BINDING_ROW_BYTES - base));
    assert_eq!(
        estimate_tab_binding_row_bytes(&binding),
        MAX_TAB_BINDING_ROW_BYTES
    );

    let mut grant = v1::ThreadReadGrant {
        r#ref: r("thread_read_grant", "max", 1),
        thread_id: "t".into(),
        grantee_id: "g".into(),
        granted_by: "owner".into(),
        created_at: None,
        revoked_at: None,
        grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
        mission_id: "m".into(),
        revoked_by: None,
    };
    let base = estimate_thread_read_grant_row_bytes(&grant);
    grant.thread_id = "t".repeat(MAX_THREAD_READ_GRANT_ROW_BYTES - base + 1);
    assert_eq!(
        estimate_thread_read_grant_row_bytes(&grant),
        MAX_THREAD_READ_GRANT_ROW_BYTES
    );

    let mut adoption = v1::PlanAdoption {
        node_id: "n".into(),
        agent_id: "a".into(),
        adopted_at_sha: String::new(),
        dirty_snapshot_ref: None,
        adopted_at: None,
    };
    let base = estimate_plan_adoption_row_bytes(&adoption);
    adoption.agent_id = "a".repeat(MAX_PLAN_ADOPTION_ROW_BYTES - base + 1);
    assert_eq!(
        estimate_plan_adoption_row_bytes(&adoption),
        MAX_PLAN_ADOPTION_ROW_BYTES
    );

    let mut artifact = v1::DesignArtifact {
        r#ref: r("design_artifact", "max", 1),
        plan_id: "plan".into(),
        node_id: "node".into(),
        source: Some(v1::design_artifact::Source::Path("ui/x.akd".into())),
        content_digest: "b".repeat(64),
        revision: 1,
    };
    let base = estimate_design_artifact_row_bytes(&artifact);
    artifact.source = Some(v1::design_artifact::Source::Path(format!(
        "ui/{}.akd",
        "x".repeat(MAX_DESIGN_ARTIFACT_ROW_BYTES - base + 1)
    )));
    assert_eq!(
        estimate_design_artifact_row_bytes(&artifact),
        MAX_DESIGN_ARTIFACT_ROW_BYTES
    );

    let mut gate = design_gate("max-gate", Some(artifact.clone()));
    gate.reason = Some("r".repeat(akort_proto::MAX_DESIGN_WAIVER_REASON_BYTES));
    gate.decided_by = Some(String::new());
    let base = estimate_design_gate_row_bytes(&gate);
    gate.decided_by = Some("d".repeat(MAX_DESIGN_GATE_ROW_BYTES - base));
    assert_eq!(
        estimate_design_gate_row_bytes(&gate),
        MAX_DESIGN_GATE_ROW_BYTES
    );

    let mut status = update_status();
    status.available.as_mut().unwrap().changelog = String::new();
    let base = estimate_update_status_row_bytes(&status);
    status.available.as_mut().unwrap().changelog = "c".repeat(MAX_UPDATE_STATUS_ROW_BYTES - base);
    assert_eq!(
        estimate_update_status_row_bytes(&status),
        MAX_UPDATE_STATUS_ROW_BYTES
    );

    let mut manifest = v1::ImportManifest {
        r#ref: r("import_manifest", "max", 1),
        source_ref: r("import_source", "s", 1),
        status: Some(v1::ImportStatus::Previewed as i32),
        item_count: 1,
        duplicate_count: 0,
        created_at: None,
    };
    let base = estimate_import_manifest_row_bytes(&manifest);
    manifest.source_ref.as_mut().unwrap().id = "s".repeat(MAX_IMPORT_MANIFEST_ROW_BYTES - base + 1);
    assert_eq!(
        estimate_import_manifest_row_bytes(&manifest),
        MAX_IMPORT_MANIFEST_ROW_BYTES
    );

    let mut item = import_item("max", "manifest");
    item.source_path = String::new();
    let base = estimate_import_item_row_bytes(&item);
    item.source_path = "p".repeat(MAX_IMPORT_ITEM_ROW_BYTES - base);
    assert_eq!(
        estimate_import_item_row_bytes(&item),
        MAX_IMPORT_ITEM_ROW_BYTES
    );

    let witness = max_witness();
    akort_proto::validate_red_before_green(&witness).unwrap();
    let mut entry = v1::GuideEntry {
        r#ref: r("guide_entry", "max", 1),
        pr_id: "pr".into(),
        ordinal: 1,
        title: String::new(),
        summary: "s".repeat(2_048),
        quote: None,
        red_before_green: Some(witness),
    };
    let base = estimate_pr_guide_entry_row_bytes(&entry);
    entry.title = "t".repeat(MAX_PR_GUIDE_ENTRY_ROW_BYTES - base);
    assert_eq!(
        estimate_pr_guide_entry_row_bytes(&entry),
        MAX_PR_GUIDE_ENTRY_ROW_BYTES
    );
    let mut view = StoreSnapshot::default();
    view.apply_account_source(source.clone()).unwrap();
    view.apply_model_approval_policy(policy.clone()).unwrap();
    view.apply_tab_binding(binding.clone()).unwrap();
    view.apply_thread_read_grant(grant.clone()).unwrap();
    view.apply_plan_adoption(adoption.clone()).unwrap();
    view.apply_design_gate(gate.clone()).unwrap();
    view.apply_design_artifact(artifact.clone()).unwrap();
    view.apply_update_status(status.clone()).unwrap();
    view.apply_import_manifest(manifest.clone()).unwrap();
    view.apply_import_item(item.clone()).unwrap();
    view.apply_pr_guide_entry(entry.clone()).unwrap();
    assert_eq!(view.account_sources.len(), 1);
    assert_eq!(view.model_approval_policies.len(), 1);
    assert_eq!(view.tab_bindings.len(), 1);
    assert_eq!(view.thread_read_grants.len(), 1);
    assert_eq!(view.plan_adoptions.len(), 1);
    assert_eq!(view.design_gates.len(), 1);
    assert_eq!(view.design_artifacts.len(), 1);
    assert!(view.update_status().is_some());
    assert_eq!(view.import_manifests.len(), 1);
    assert_eq!(view.import_items.len(), 1);
    assert_eq!(view.pr_guides.len(), 1);

    let mut oversized = Vec::new();
    {
        let mut row = source.clone();
        row.r#ref = r("account_source", "over", 1);
        row.label.push('x');
        assert!(estimate_account_source_row_bytes(&row) > MAX_ACCOUNT_SOURCE_ROW_BYTES);
        let before = view.account_sources.clone();
        assert!(matches!(
            view.apply_account_source(row.clone()),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.account_sources));
        oversized.push("account_source");
    }
    {
        let mut row = policy.clone();
        row.role_key.push('x');
        assert!(
            estimate_model_approval_policy_row_bytes(&row) > MAX_MODEL_APPROVAL_POLICY_ROW_BYTES
        );
        let before = view.model_approval_policies.clone();
        assert!(matches!(
            view.apply_model_approval_policy(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.model_approval_policies));
        oversized.push("model_approval_policy");
    }
    {
        let mut row = binding.clone();
        row.r#ref = r("tab_binding", "over", 1);
        row.origin.push('x');
        assert!(estimate_tab_binding_row_bytes(&row) > MAX_TAB_BINDING_ROW_BYTES);
        let before = view.tab_bindings.clone();
        assert!(matches!(
            view.apply_tab_binding(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.tab_bindings));
        oversized.push("tab_binding");
    }
    {
        let mut row = grant.clone();
        row.r#ref = r("thread_read_grant", "over", 1);
        row.thread_id.push('x');
        assert!(estimate_thread_read_grant_row_bytes(&row) > MAX_THREAD_READ_GRANT_ROW_BYTES);
        let before = view.thread_read_grants.clone();
        assert!(matches!(
            view.apply_thread_read_grant(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.thread_read_grants));
        oversized.push("thread_read_grant");
    }
    {
        let mut row = adoption.clone();
        row.node_id = "over".into();
        row.agent_id.push('x');
        assert!(estimate_plan_adoption_row_bytes(&row) > MAX_PLAN_ADOPTION_ROW_BYTES);
        let before = view.plan_adoptions.clone();
        assert!(matches!(
            view.apply_plan_adoption(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.plan_adoptions));
        oversized.push("plan_adoption");
    }
    {
        let mut row = artifact.clone();
        row.r#ref = r("design_artifact", "over", 1);
        if let Some(v1::design_artifact::Source::Path(path)) = row.source.as_mut() {
            let stem = path.strip_suffix(".akd").unwrap();
            *path = format!("{stem}xx.akd");
        }
        assert!(estimate_design_artifact_row_bytes(&row) > MAX_DESIGN_ARTIFACT_ROW_BYTES);
        let before = view.design_artifacts.clone();
        let gates_before = view.design_gates.clone();
        assert!(matches!(
            view.apply_design_artifact(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.design_artifacts));
        assert!(Arc::ptr_eq(&gates_before, &view.design_gates));
        oversized.push("design_artifact");
    }
    {
        let mut row = gate.clone();
        row.decided_by.as_mut().unwrap().push('x');
        assert!(estimate_design_gate_row_bytes(&row) > MAX_DESIGN_GATE_ROW_BYTES);
        let before = view.design_gates.clone();
        let artifacts_before = view.design_artifacts.clone();
        assert!(matches!(
            view.apply_design_gate(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.design_gates));
        assert!(Arc::ptr_eq(&artifacts_before, &view.design_artifacts));
        oversized.push("design_gate");
    }
    {
        let mut row = status.clone();
        row.available.as_mut().unwrap().changelog.push('x');
        assert!(estimate_update_status_row_bytes(&row) > MAX_UPDATE_STATUS_ROW_BYTES);
        let before = view.update_status.clone();
        assert!(matches!(
            view.apply_update_status(row),
            Err(ClientError::InvalidArgument(_))
        ));
        let after = view.update_status.clone().unwrap();
        assert!(Arc::ptr_eq(&before.unwrap(), &after));
        oversized.push("update_status");
    }
    {
        let mut row = manifest.clone();
        row.r#ref = r("import_manifest", "over", 1);
        row.source_ref.as_mut().unwrap().id.push('x');
        assert!(estimate_import_manifest_row_bytes(&row) > MAX_IMPORT_MANIFEST_ROW_BYTES);
        let before = view.import_manifests.clone();
        assert!(matches!(
            view.apply_import_manifest(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.import_manifests));
        oversized.push("import_manifest");
    }
    {
        let mut row = item.clone();
        row.r#ref = r("import_item", "over", 1);
        row.source_path.push('x');
        assert!(estimate_import_item_row_bytes(&row) > MAX_IMPORT_ITEM_ROW_BYTES);
        let before = view.import_items.clone();
        assert!(matches!(
            view.apply_import_item(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.import_items));
        oversized.push("import_item");
    }
    {
        let mut row = entry.clone();
        row.r#ref = r("guide_entry", "over", 1);
        row.title.push('x');
        assert!(estimate_pr_guide_entry_row_bytes(&row) > MAX_PR_GUIDE_ENTRY_ROW_BYTES);
        let before = view.pr_guides.clone();
        assert!(matches!(
            view.apply_pr_guide_entry(row),
            Err(ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.pr_guides));
        oversized.push("guide_entry");
    }
    assert_eq!(oversized.len(), 11);

    let mut caps = StoreSnapshot::default();
    for i in 0..MAX_ACCOUNT_SOURCES {
        caps.apply_account_source(account_source(&format!("s{i:04}"), "claude", 1, i as u32))
            .unwrap();
    }
    assert_eq!(caps.account_sources.len(), MAX_ACCOUNT_SOURCES);
    caps.apply_account_source(account_source("s-new", "claude", 1, 0))
        .unwrap();
    assert_eq!(caps.account_sources.len(), MAX_ACCOUNT_SOURCES);
    assert!(!caps.account_sources.contains_key("s0000"));

    for i in 0..MAX_MODEL_APPROVAL_POLICIES {
        caps.apply_model_approval_policy(model_policy("role", &format!("m{i:04}"), 1))
            .unwrap();
    }
    assert_eq!(
        caps.model_approval_policies.len(),
        MAX_MODEL_APPROVAL_POLICIES
    );
    caps.apply_model_approval_policy(model_policy("role", "m-new", 1))
        .unwrap();
    assert_eq!(
        caps.model_approval_policies.len(),
        MAX_MODEL_APPROVAL_POLICIES
    );

    for i in 0..MAX_TAB_BINDINGS {
        caps.apply_tab_binding(tab_binding(&format!("b{i:04}"), "m", "a"))
            .unwrap();
    }
    assert_eq!(caps.tab_bindings.len(), MAX_TAB_BINDINGS);
    caps.apply_tab_binding(tab_binding("b-new", "m", "a"))
        .unwrap();
    assert_eq!(caps.tab_bindings.len(), MAX_TAB_BINDINGS);

    for i in 0..MAX_THREAD_READ_GRANTS {
        caps.apply_thread_read_grant(read_grant(&format!("g{i:04}"), "th", "a", 1))
            .unwrap();
    }
    assert_eq!(caps.thread_read_grants.len(), MAX_THREAD_READ_GRANTS);
    caps.apply_thread_read_grant(read_grant("g-new", "th", "a", 1))
        .unwrap();
    assert_eq!(caps.thread_read_grants.len(), MAX_THREAD_READ_GRANTS);

    for i in 0..MAX_PLAN_ADOPTIONS {
        caps.apply_plan_adoption(plan_adoption(&format!("n{i:04}"), "a"))
            .unwrap();
    }
    assert_eq!(caps.plan_adoptions.len(), MAX_PLAN_ADOPTIONS);
    caps.apply_plan_adoption(plan_adoption("n-new", "a"))
        .unwrap();
    assert_eq!(caps.plan_adoptions.len(), MAX_PLAN_ADOPTIONS);

    for i in 0..MAX_DESIGN_GATES {
        caps.apply_design_gate(design_gate(&format!("n{i:04}"), None))
            .unwrap();
    }
    assert_eq!(caps.design_gates.len(), MAX_DESIGN_GATES);
    caps.apply_design_gate(design_gate("n-new", None)).unwrap();
    assert_eq!(caps.design_gates.len(), MAX_DESIGN_GATES);

    for i in 0..MAX_DESIGN_ARTIFACTS {
        caps.apply_design_artifact(design_artifact(&format!("a{i:04}"), "n", 1))
            .unwrap();
    }
    assert_eq!(caps.design_artifacts.len(), MAX_DESIGN_ARTIFACTS);
    caps.apply_design_artifact(design_artifact("a-new", "n", 1))
        .unwrap();
    assert_eq!(caps.design_artifacts.len(), MAX_DESIGN_ARTIFACTS);

    for i in 0..MAX_IMPORT_MANIFESTS {
        caps.apply_import_manifest(v1::ImportManifest {
            r#ref: r("import_manifest", &format!("im{i:04}"), 1),
            ..Default::default()
        })
        .unwrap();
    }
    assert_eq!(caps.import_manifests.len(), MAX_IMPORT_MANIFESTS);
    caps.apply_import_manifest(v1::ImportManifest {
        r#ref: r("import_manifest", "im-new", 1),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(caps.import_manifests.len(), MAX_IMPORT_MANIFESTS);

    for i in 0..MAX_IMPORT_ITEMS {
        caps.apply_import_item(import_item(&format!("ii{i:04}"), "m"))
            .unwrap();
    }
    assert_eq!(caps.import_items.len(), MAX_IMPORT_ITEMS);
    caps.apply_import_item(import_item("ii-new", "m")).unwrap();
    assert_eq!(caps.import_items.len(), MAX_IMPORT_ITEMS);

    for i in 0..MAX_PR_GUIDE_ENTRIES {
        caps.apply_pr_guide_entry(guide_entry(&format!("g{i:04}"), "pr", i as u64))
            .unwrap();
    }
    assert_eq!(caps.pr_guides.len(), MAX_PR_GUIDE_ENTRIES);
    caps.apply_pr_guide_entry(guide_entry("g-new", "pr", 0))
        .unwrap();
    assert_eq!(caps.pr_guides.len(), MAX_PR_GUIDE_ENTRIES);
    assert!(caps.stale.is_empty());
    let _ = Change::Deleted(r("agent", "x", 0).unwrap());
}

#[test]
fn wave4_receipt_completed_settles_sql_only_pending_commands() {
    use akort_client::v1::event::Change;
    use akort_client::{PendingCommand, PendingPhase, PendingPreview, StoreSnapshot};

    let sql_only_results = [
        "account_source",
        "account_sources",
        "model_approval_policy",
        "tab_binding",
        "thread_read_grant",
        "plan_adoption",
        "design_gate",
        "design_artifact",
        "update_status",
        "import_manifest",
        "import_item",
        "guide_entry",
    ];
    let mut view = StoreSnapshot::default();
    let mut ids = Vec::new();
    for (index, _kind) in sql_only_results.iter().enumerate() {
        let id = format!("sql-req-{index}");
        ids.push(id.clone());
        Arc::make_mut(&mut view.pending).insert(
            id.clone(),
            PendingCommand {
                client_request_id: id.clone(),
                method: "sql_only_command",
                target: None,
                phase: PendingPhase::Accepted,
                preview: PendingPreview::None,
            },
        );
    }
    for (index, (kind, id)) in sql_only_results.iter().zip(&ids).enumerate() {
        let receipt = v1::Receipt {
            client_request_id: id.clone(),
            phase: Some(v1::ReceiptPhase::Completed as i32),
            result: Some(v1::Ref {
                kind: (*kind).into(),
                id: format!("entity-{index}"),
                revision: 1,
                environment_id: ENV.into(),
            }),
            ..Default::default()
        };
        view.try_apply_change(Change::Receipt(receipt)).unwrap();
        assert!(
            !view.pending.contains_key(id),
            "{kind} must settle on Completed without a streamed entity"
        );
        assert_eq!(
            view.receipts[id].phase,
            Some(v1::ReceiptPhase::Completed as i32)
        );
    }
    assert!(view.pending.is_empty());
    assert_eq!(view.receipts.len(), sql_only_results.len());

    let tracked = "tracked-req";
    Arc::make_mut(&mut view.pending).insert(
        tracked.into(),
        PendingCommand {
            client_request_id: tracked.into(),
            method: "create_thread",
            target: None,
            phase: PendingPhase::Sending,
            preview: PendingPreview::None,
        },
    );
    view.try_apply_change(Change::Receipt(v1::Receipt {
        client_request_id: tracked.into(),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        result: Some(v1::Ref {
            kind: "agent".into(),
            id: "a-missing".into(),
            revision: 5,
            environment_id: ENV.into(),
        }),
        ..Default::default()
    }))
    .unwrap();
    assert!(
        view.pending.contains_key(tracked),
        "tracked Completed waits for the confirmed entity"
    );
    view.try_apply_change(Change::Agent(v1::Agent {
        r#ref: r("agent", "a-missing", 5),
        ..Default::default()
    }))
    .unwrap();
    view.try_apply_change(Change::Receipt(v1::Receipt {
        client_request_id: tracked.into(),
        phase: Some(v1::ReceiptPhase::Completed as i32),
        result: Some(v1::Ref {
            kind: "agent".into(),
            id: "a-missing".into(),
            revision: 5,
            environment_id: ENV.into(),
        }),
        ..Default::default()
    }))
    .unwrap();
    assert!(view.pending.is_empty());

    Arc::make_mut(&mut view.pending).insert(
        "rejected-req".into(),
        PendingCommand {
            client_request_id: "rejected-req".into(),
            method: "remove_account_source",
            target: None,
            phase: PendingPhase::Accepted,
            preview: PendingPreview::None,
        },
    );
    view.try_apply_change(Change::Receipt(v1::Receipt {
        client_request_id: "rejected-req".into(),
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        ..Default::default()
    }))
    .unwrap();
    assert!(view.pending.is_empty());
}
