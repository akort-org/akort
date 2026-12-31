use super::*;

#[tokio::test]
async fn wave4_account_sources_reads_and_commands_round_trip() {
    let (client, state) = mock_with_state();
    state.responses.lock().list_account_sources = Some(Ok(v1::ListAccountSourcesResponse {
        accounts_root: Some("/srv/akort/accounts".into()),
        ..account_sources(vec![
            account_source("src-1", 1, 1),
            account_source("src-2", 1, 0),
        ])
    }));
    let store = AkortStore::new(client, scope());
    assert_eq!(store.snapshot().accounts_root, None);

    let listed = store.refresh_account_sources().await.unwrap();
    assert_eq!(listed.rows.len(), 2);
    assert!(listed.complete);
    assert_eq!(listed.next_page_token, None);
    let s = store.snapshot();
    assert_eq!(s.accounts_root.as_deref(), Some("/srv/akort/accounts"));
    assert_eq!(s.account_sources.len(), 2);
    let order: Vec<&str> = s
        .account_sources_for_harness("claude")
        .iter()
        .map(|source| source.r#ref.as_ref().unwrap().id.as_str())
        .collect();
    assert_eq!(order, ["src-2", "src-1"]);
    let request: v1::ListAccountSourcesRequest = last_decoded(&state, "list_account_sources");
    assert_eq!(
        request.window.unwrap().target.unwrap().environment_id,
        ENV_LOCAL
    );

    state.responses.lock().list_account_sources =
        Some(Ok(account_sources(vec![account_source("src-2", 1, 0)])));
    store.refresh_account_sources().await.unwrap();
    assert_eq!(
        store
            .snapshot()
            .account_sources
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["src-2"]
    );
    let root = &store.snapshot().accounts_root;
    assert_eq!(*root, None, "a host that reports no folder shows none");

    let added = account_source("src-3", 1, 2);
    done(store.add_account_source(added.clone())).await;
    let request: v1::AddAccountSourceRequest = last_decoded(&state, "add_account_source");
    assert_eq!(request.source.unwrap(), added);
    let meta = request.meta.unwrap();
    assert_eq!(meta.device_id, DEVICE);
    assert_eq!(meta.target.unwrap().environment_id, ENV_LOCAL);

    let mut updated = account_source("src-3", 2, 1);
    updated.label = "renamed".into();
    done(store.update_account_source(updated.clone())).await;
    let request: v1::UpdateAccountSourceRequest = last_decoded(&state, "update_account_source");
    assert_eq!(request.source.unwrap(), updated);

    done(store.remove_account_source("src-3")).await;
    let request: v1::RemoveAccountSourceRequest = last_decoded(&state, "remove_account_source");
    assert_eq!(request.source_id, "src-3");

    done(store.reorder_account_sources("claude", vec!["src-2".into(), "src-1".into()])).await;
    let request: v1::ReorderAccountSourcesRequest = last_decoded(&state, "reorder_account_sources");
    assert_eq!(request.harness_key, "claude");
    assert_eq!(request.source_ids, ["src-2", "src-1"]);
    assert!(store.snapshot().pending.is_empty());
    store.close();
}

#[tokio::test]
async fn wave4_needs_you_grants_and_policy_round_trip() {
    let (client, state) = mock_with_state();
    let policy = model_policy("reviewer", MODEL_GPT5);
    state.responses.lock().get_model_approval_policy = Some(Ok(policy.clone()));
    state.responses.lock().list_thread_read_grants = Some(Ok(v1::ListThreadReadGrantsResponse {
        rows: vec![
            grant("g-1", THREAD_COORDINATOR, "agent-a"),
            grant("g-2", THREAD_COORDINATOR, "agent-b"),
        ],
        ..Default::default()
    }));
    let store = AkortStore::new(client, scope());

    let fetched = store
        .model_approval_policy("reviewer", MODEL_GPT5)
        .await
        .unwrap();
    assert_eq!(fetched, policy);
    let request: v1::GetModelApprovalPolicyRequest =
        last_decoded(&state, "get_model_approval_policy");
    assert_eq!(
        (request.role_key.as_str(), request.model_key.as_str()),
        ("reviewer", MODEL_GPT5)
    );
    let s = store.snapshot();
    assert_eq!(
        s.model_approval_policies[&("reviewer".into(), MODEL_GPT5.into())],
        policy
    );

    let new_policy = v1::ModelApprovalPolicy {
        role_key: "builder".into(),
        model_key: MODEL_GPT5.into(),
        policy_revision: 2,
        ..Default::default()
    };
    done(store.set_model_approval_policy(new_policy.clone())).await;
    let request: v1::SetModelApprovalPolicyRequest =
        last_decoded(&state, "set_model_approval_policy");
    assert_eq!(request.meta.unwrap().expected_revision, 2);
    assert_eq!(request.policy.unwrap(), new_policy);

    let binding = model_binding();
    done(store.approve_model("req-1", binding.clone())).await;
    let request: v1::ApproveModelRequest = last_decoded(&state, "approve_model");
    assert_eq!(request.request_id, "req-1");
    assert_eq!(request.binding.unwrap(), binding);
    assert_eq!(
        request.meta.unwrap().target.unwrap().entity_id.as_deref(),
        Some("req-1")
    );

    done(store.deny_model("req-1")).await;
    let request: v1::DenyModelRequest = last_decoded(&state, "deny_model");
    assert_eq!(request.request_id, "req-1");

    done(store.answer_browser_origin_approval("req-2", v1::ApprovalDecision::AllowOnce)).await;
    let request: v1::AnswerRequestRequest = last_decoded(&state, "answer_request");
    assert_eq!(request.request_id, "req-2");
    assert_eq!(
        request.answer.unwrap().answer,
        Some(v1::request_answer::Answer::Approval(
            v1::ApprovalDecision::AllowOnce as i32
        ))
    );

    done(store.create_thread_read_grant(
        THREAD_COORDINATOR,
        "agent-a",
        v1::ThreadReadGranteeKind::Agent,
    ))
    .await;
    let request: v1::CreateThreadReadGrantRequest =
        last_decoded(&state, "create_thread_read_grant");
    assert_eq!(request.thread_id, THREAD_COORDINATOR);
    assert_eq!(request.grantee_id, "agent-a");
    assert_eq!(
        request.grantee_kind,
        Some(v1::ThreadReadGranteeKind::Agent as i32)
    );
    let meta = request.meta.unwrap();
    assert_eq!(
        meta.target.unwrap().thread_id.as_deref(),
        Some(THREAD_COORDINATOR)
    );

    done(store.revoke_thread_read_grant("g-1")).await;
    let request: v1::RevokeThreadReadGrantRequest =
        last_decoded(&state, "revoke_thread_read_grant");
    assert_eq!(request.grant_id, "g-1");

    let listed = store.refresh_thread_read_grants().await.unwrap();
    assert_eq!(listed.rows.len(), 2);
    assert!(listed.complete);
    assert_eq!(listed.next_page_token, None);
    let s = store.snapshot();
    assert_eq!(s.thread_read_grants.len(), 2);
    assert_eq!(s.active_thread_read_grants(THREAD_COORDINATOR).len(), 2);
    assert_eq!(s.thread_read_grants_for_grantee("agent-b").len(), 1);
    assert!(s.pending.is_empty());
    store.close();
}

#[tokio::test]
async fn wave4_lane_inspection_without_adoption_evicts_the_cached_adopter() {
    let (client, state) = mock_with_state();
    let adoption = v1::PlanAdoption {
        node_id: NODE_MAP_VIEW.into(),
        agent_id: AGENT_MAP_VIEW.into(),
        adopted_at_sha: "b".repeat(40),
        ..Default::default()
    };
    let inspect = |adoption: Option<v1::PlanAdoption>| {
        state.responses.lock().lane_inspect = Some(Ok(v1::LaneInspection {
            target: Some(target()),
            adoption,
            ..Default::default()
        }));
    };
    let store = AkortStore::new(client, scope());

    inspect(Some(adoption.clone()));
    store.lane_inspection(NODE_MAP_VIEW).await.unwrap();
    assert_eq!(
        store.snapshot().plan_adoption(NODE_MAP_VIEW),
        Some(&adoption)
    );

    inspect(None);
    store.lane_inspection(NODE_MAP_VIEW).await.unwrap();
    let s = store.snapshot();
    assert_eq!(s.plan_adoption(NODE_MAP_VIEW), None);
    assert!(s.plan_adoptions.is_empty());
    assert!(s.adoptions_for_agent(AGENT_MAP_VIEW).is_empty());

    let readopted = v1::PlanAdoption {
        agent_id: AGENT_LOCATION_STREAM.into(),
        ..adoption
    };
    inspect(Some(readopted.clone()));
    store.lane_inspection(NODE_MAP_VIEW).await.unwrap();
    assert_eq!(
        store.snapshot().live_plan_adoptions(),
        vec![&readopted],
        "a later adoption is cached again"
    );
    store.close();
}

#[tokio::test]
async fn wave4_adopt_plan_tree_and_design_round_trip() {
    let (client, state) = mock_with_state();
    let artifact = design_artifact(NODE_MAP_VIEW, "art-1", 2);
    let gate = design_gate(NODE_MAP_VIEW, &artifact);
    let lane_gate = v1::LaneGate {
        target: Some(target()),
        eligible: true,
        head_sha: "a".repeat(40),
        blocker_count: 0,
        ..Default::default()
    };
    let adoption = v1::PlanAdoption {
        node_id: NODE_MAP_VIEW.into(),
        agent_id: AGENT_MAP_VIEW.into(),
        adopted_at_sha: "b".repeat(40),
        ..Default::default()
    };
    {
        let mut r = state.responses.lock();
        r.lane_inspect = Some(Ok(v1::LaneInspection {
            target: Some(target()),
            gate: Some(lane_gate.clone()),
            adoption: Some(adoption.clone()),
            ..Default::default()
        }));
        r.get_design_gate = Some(Ok(gate.clone()));
    }
    let store = AkortStore::new(client, scope());

    let inspection = store.lane_inspection(NODE_MAP_VIEW).await.unwrap();
    assert_eq!(inspection.gate.unwrap(), lane_gate);
    let s = store.snapshot();
    assert_eq!(s.lane_gates[&NODE_MAP_VIEW.to_owned()], lane_gate);
    assert_eq!(s.plan_adoption(NODE_MAP_VIEW), Some(&adoption));
    assert_eq!(s.adoptions_for_agent(AGENT_MAP_VIEW), vec![&adoption]);
    let request: v1::Target = last_decoded(&state, "lane_inspect");
    assert_eq!(request.node_id.as_deref(), Some(NODE_MAP_VIEW));

    done(store.adopt_agent(NODE_POSITION_EVENT, AGENT_LOCATION_STREAM)).await;
    let request: v1::AdoptAgentRequest = last_decoded(&state, "adopt_agent");
    assert_eq!(request.agent_id, AGENT_LOCATION_STREAM);
    assert_eq!(
        request.meta.unwrap().target.unwrap().node_id.as_deref(),
        Some(NODE_POSITION_EVENT)
    );

    done(store.update_scope(
        AGENT_LOCATION_STREAM,
        MISSION_LIVE,
        3,
        v1::LeadScopePatch {
            objective: Some("Ship the map".into()),
            ..Default::default()
        },
    ))
    .await;
    let request: v1::UpdateScopeRequest = last_decoded(&state, "update_scope");
    assert_eq!(request.expected_revision, 3);
    assert_eq!(
        request.patch.unwrap().objective.as_deref(),
        Some("Ship the map")
    );
    let meta = request.meta.unwrap();
    assert_eq!(meta.expected_revision, 3);
    let scope_target = meta.target.unwrap();
    assert_eq!(
        scope_target.entity_id.as_deref(),
        Some(AGENT_LOCATION_STREAM)
    );
    assert_eq!(scope_target.mission_id.as_deref(), Some(MISSION_LIVE));

    done(store.open_wave(
        AGENT_LOCATION_STREAM,
        "wave-new",
        Some(v1::WaveRule::All),
        Some(2),
        Some(v1::WaveFailurePolicy::FailFast),
    ))
    .await;
    let request: v1::OpenWaveRequest = last_decoded(&state, "open_wave");
    assert_eq!(request.wave_id, "wave-new");
    assert_eq!(request.parent_id, AGENT_LOCATION_STREAM);
    assert_eq!(request.rule, Some(v1::WaveRule::All as i32));
    assert_eq!(request.expected_count, Some(2));
    assert_eq!(
        request.failure_policy,
        Some(v1::WaveFailurePolicy::FailFast as i32)
    );

    done(store.seal_wave("wave-new", 4)).await;
    let request: v1::SealWaveRequest = last_decoded(&state, "seal_wave");
    assert_eq!(request.wave_id, "wave-new");
    assert_eq!(request.expected_generation, 4);
    assert_eq!(
        request.meta.unwrap().target.unwrap().entity_id.as_deref(),
        Some("wave-new")
    );

    done(store.notify_watcher_parent(
        "watch-1",
        2,
        "trigger-a",
        "idem-1",
        ref_of("landing_stage", "stage-1", 1),
    ))
    .await;
    let request: v1::NotifyWatcherParentRequest = last_decoded(&state, "notify_watcher_parent");
    assert_eq!(request.watcher_id, "watch-1");
    assert_eq!(request.watcher_generation, 2);
    assert_eq!(request.trigger_key, "trigger-a");
    assert_eq!(request.notification_idempotency_key, "idem-1");
    assert_eq!(request.result_ref.unwrap().id, "stage-1");

    done(store.declare_resource("gpu", 3)).await;
    let request: v1::DeclareResourceRequest = last_decoded(&state, "declare_resource");
    assert_eq!(request.resource_key, "gpu");
    assert_eq!(request.capacity, 3);

    let attestation = v1::LaneAttestation {
        head_sha: "b".repeat(40),
        diffstat: "1 file changed".into(),
        tests_passed: 12,
        tests_failed: 0,
        ..Default::default()
    };
    done(store.mark_done_with_attestation(NODE_MAP_VIEW, attestation.clone())).await;
    let request: v1::MarkDoneRequest = last_decoded(&state, "mark_done");
    assert_eq!(request.attestation.unwrap(), attestation);
    assert_eq!(
        request.meta.unwrap().target.unwrap().node_id.as_deref(),
        Some(NODE_MAP_VIEW)
    );

    done(store.attach_design_path(NODE_MAP_VIEW, "ui/flow.akd", &digest())).await;
    let request: v1::AttachDesignRequest = last_decoded(&state, "attach_design");
    assert_eq!(
        request.source,
        Some(v1::attach_design_request::Source::Path(
            "ui/flow.akd".into()
        ))
    );
    assert_eq!(request.content_digest, digest());
    let meta = request.meta.unwrap();
    assert_eq!(
        meta.target.as_ref().unwrap().node_id.as_deref(),
        Some(NODE_MAP_VIEW)
    );
    assert_eq!(
        meta.target.unwrap().entity_id.as_deref(),
        Some(NODE_MAP_VIEW)
    );

    done(store.attach_design_external(NODE_MAP_VIEW, ".figma/flow", &digest())).await;
    let request: v1::AttachDesignRequest = last_decoded(&state, "attach_design");
    assert_eq!(
        request.source,
        Some(v1::attach_design_request::Source::ExternalRef(
            ".figma/flow".into()
        ))
    );
    assert_eq!(state.call_count("attach_design"), 2);

    let fetched = store.design_gate(NODE_MAP_VIEW).await.unwrap();
    assert_eq!(fetched, gate);
    let s = store.snapshot();
    assert_eq!(s.design_gate(NODE_MAP_VIEW), Some(&gate));
    assert_eq!(s.design_artifact("art-1"), Some(&artifact));
    assert_eq!(s.design_artifacts_for_node(NODE_MAP_VIEW), vec![&artifact]);
    assert!(
        matches!(
            s.design_artifact("art-1").unwrap().source,
            Some(v1::design_artifact::Source::Path(_))
        ),
        "lightweight metadata only; no inline bytes"
    );
    let request: v1::Target = last_decoded(&state, "get_design_gate");
    assert_eq!(request.node_id.as_deref(), Some(NODE_MAP_VIEW));
    assert_eq!(request.entity_id.as_deref(), Some(NODE_MAP_VIEW));

    done(store.approve_design(NODE_MAP_VIEW, 7, 2, &digest())).await;
    let request: v1::ApproveDesignRequest = last_decoded(&state, "approve_design");
    assert_eq!(request.artifact_revision, 2);
    assert_eq!(request.content_digest, digest());
    assert_eq!(request.meta.unwrap().expected_revision, 7);

    done(store.revise_design(NODE_MAP_VIEW, 7, 2, "tighten spacing")).await;
    let request: v1::ReviseDesignRequest = last_decoded(&state, "revise_design");
    assert_eq!(request.artifact_revision, 2);
    assert_eq!(request.feedback, "tighten spacing");
    assert_eq!(request.meta.unwrap().expected_revision, 7);

    done(store.waive_design_gate(NODE_MAP_VIEW, 7, "owner approved")).await;
    let request: v1::WaiveDesignGateRequest = last_decoded(&state, "waive_design_gate");
    assert_eq!(request.reason, "owner approved");
    let meta = request.meta.unwrap();
    assert_eq!(meta.expected_revision, 7);
    assert_eq!(meta.target.unwrap().node_id.as_deref(), Some(NODE_MAP_VIEW));
    assert!(store.snapshot().pending.is_empty());
    store.close();
}

#[tokio::test]
async fn wave4_updates_imports_guides_tabs_and_bridge_round_trip() {
    let (client, state) = mock_with_state();
    state.responses.lock().get_update_status = Some(Ok(update_status()));
    state.responses.lock().list_imports = Some(Ok(v1::ListImportsResponse {
        rows: vec![manifest("imp-1"), manifest("imp-2")],
        ..Default::default()
    }));
    state.responses.lock().list_import_items = Some(Ok(v1::ListImportItemsResponse {
        rows: vec![
            import_item("ii-1", "imp-1"),
            import_item("ii-wrong", "imp-2"),
        ],
        ..Default::default()
    }));
    state.responses.lock().list_review_guide = Some(Ok(v1::ListReviewGuideResponse {
        rows: vec![
            guide_entry("g-1", PR_248, 1),
            guide_entry("g-2", PR_248, 2),
            guide_entry("g-other", PR_193, 1),
        ],
        ..Default::default()
    }));
    state.responses.lock().list_tab_bindings = Some(Ok(v1::ListTabBindingsResponse {
        rows: vec![
            tab_binding("tab-1", MISSION_LIVE),
            tab_binding("tab-2", MISSION_SEARCH),
        ],
        ..Default::default()
    }));
    let store = AkortStore::new(client, scope());

    let status = store.refresh_update_status().await.unwrap();
    assert_eq!(status.current_version, "1.0.0");
    let s = store.snapshot();
    assert_eq!(s.update_status(), Some(&status));
    assert_eq!(s.update_phase(), Some(v1::UpdatePhase::Available));
    assert!(s.has_available_update());
    let request: v1::GetUpdateStatusRequest = last_decoded(&state, "get_update_status");
    assert_eq!(request.target.unwrap().environment_id, ENV_LOCAL);

    done(store.check_for_update(Some("https://updates.example.com/manifest.json".into()))).await;
    let request: v1::CheckForUpdateRequest = last_decoded(&state, "check_for_update");
    assert_eq!(
        request.manifest_url.as_deref(),
        Some("https://updates.example.com/manifest.json")
    );

    done(store.stage_update("1.1.0")).await;
    let request: v1::StageUpdateRequest = last_decoded(&state, "stage_update");
    assert_eq!(request.version, "1.1.0");

    done(store.apply_update(
        "1.1.0",
        Some(v1::UpdateApplyTarget::Daemon),
        Some(v1::UpdateDrainMode::HibernateNow),
        Some(15),
    ))
    .await;
    let request: v1::ApplyUpdateRequest = last_decoded(&state, "apply_update");
    assert_eq!(request.version, "1.1.0");
    assert_eq!(
        request.apply_target,
        Some(v1::UpdateApplyTarget::Daemon as i32)
    );
    assert_eq!(
        request.drain_mode,
        Some(v1::UpdateDrainMode::HibernateNow as i32)
    );
    assert_eq!(request.grace_secs, Some(15));

    done(store.cancel_update(Some("1.1.0".into()))).await;
    let request: v1::CancelUpdateRequest = last_decoded(&state, "cancel_update");
    assert_eq!(request.version.as_deref(), Some("1.1.0"));

    let policy = v1::UpdatePolicy {
        auto_check: true,
        auto_stage: true,
        channel: Some(v1::UpdateChannel::Beta as i32),
        drain_grace_secs: 5,
        manifest_url: Some("https://updates.example.com/beta.json".into()),
    };
    done(store.set_update_policy(policy.clone())).await;
    let request: v1::SetUpdatePolicyRequest = last_decoded(&state, "set_update_policy");
    assert_eq!(request.policy.unwrap(), policy);

    let manifests = store.refresh_imports().await.unwrap();
    assert_eq!(manifests.rows.len(), 2);
    assert!(manifests.complete);
    assert_eq!(manifests.next_page_token, None);
    assert_eq!(store.snapshot().import_manifests.len(), 2);

    let manifest_ref = ref_of("imports", "imp-1", 1).unwrap();
    let rejected_before = store.snapshot().rejected_malformed_events;
    let items = store.import_items(manifest_ref.clone()).await.unwrap();
    assert!(items.complete);
    assert_eq!(items.next_page_token, None);
    assert_eq!(items.rows.len(), 1);
    assert_eq!(items.rows[0].r#ref.as_ref().unwrap().id, "ii-1");
    let s = store.snapshot();
    assert_eq!(s.import_items_for_manifest("imp-1").len(), 1);
    assert!(s.import_items_for_manifest("imp-2").is_empty());
    assert_eq!(s.rejected_malformed_events, rejected_before + 1);
    let request: v1::ListImportItemsRequest = last_decoded(&state, "list_import_items");
    assert_eq!(request.manifest_ref.unwrap().id, "imp-1");

    let source_ref = ref_of("imports", "src-1", 1).unwrap();
    done(store.preview_import(source_ref.clone())).await;
    let request: v1::PreviewImportRequest = last_decoded(&state, "preview_import");
    assert_eq!(request.source_ref.unwrap().id, "src-1");

    done(store.stage_import(manifest_ref.clone(), v1::DuplicatePolicy::Skip)).await;
    let request: v1::StageImportRequest = last_decoded(&state, "stage_import");
    assert_eq!(request.manifest_ref.unwrap().id, "imp-1");
    assert_eq!(request.meta.unwrap().expected_revision, 1);
    assert_eq!(
        request.duplicate_policy,
        Some(v1::DuplicatePolicy::Skip as i32)
    );

    done(store.commit_import(manifest_ref.clone())).await;
    let request: v1::CommitImportRequest = last_decoded(&state, "commit_import");
    assert_eq!(request.manifest_ref.unwrap().id, "imp-1");
    assert_eq!(request.meta.unwrap().expected_revision, 1);

    done(store.cancel_import(manifest_ref)).await;
    let request: v1::CancelImportRequest = last_decoded(&state, "cancel_import");
    assert_eq!(request.manifest_ref.unwrap().id, "imp-1");
    assert_eq!(request.meta.unwrap().expected_revision, 1);

    let copy_ref = ref_of("projects", "copy-1", 1).unwrap();
    done(store.remove_import(copy_ref, 4)).await;
    let request: v1::RemoveImportRequest = last_decoded(&state, "remove_import");
    assert_eq!(request.copy_ref.unwrap().id, "copy-1");
    assert_eq!(request.meta.unwrap().expected_revision, 4);

    done(store.generate_guide(PR_248, &"b".repeat(40))).await;
    let request: v1::GenerateGuideRequest = last_decoded(&state, "generate_guide");
    assert_eq!(request.head_sha, "b".repeat(40));
    assert_eq!(
        request.meta.unwrap().target.unwrap().entity_id.as_deref(),
        Some(PR_248)
    );

    let rejected_before = store.snapshot().rejected_malformed_events;
    let entries = store.review_guide(PR_248).await.unwrap();
    assert!(entries.complete);
    assert_eq!(entries.next_page_token, None);
    assert_eq!(
        entries
            .rows
            .iter()
            .map(|entry| entry.r#ref.as_ref().unwrap().id.as_str())
            .collect::<Vec<_>>(),
        ["g-1", "g-2"]
    );
    let s = store.snapshot();
    assert_eq!(s.pr_guide(PR_248).len(), 2);
    assert!(s.pr_guide(PR_193).is_empty());
    assert_eq!(s.rejected_malformed_events, rejected_before + 1);
    let request: v1::ListReviewGuideRequest = last_decoded(&state, "list_review_guide");
    assert_eq!(request.pr_id, PR_248);

    let binding = tab_binding("tab-3", MISSION_LIVE);
    done(store.bind_tab(binding.clone())).await;
    let request: v1::BindTabRequest = last_decoded(&state, "bind_tab");
    assert_eq!(request.binding.unwrap(), binding);
    assert_eq!(
        request.meta.unwrap().target.unwrap().mission_id.as_deref(),
        Some(MISSION_LIVE)
    );

    done(store.unbind_tab("tab-3")).await;
    let request: v1::UnbindTabRequest = last_decoded(&state, "unbind_tab");
    assert_eq!(request.binding_id, "tab-3");

    let listed = store.refresh_tab_bindings().await.unwrap();
    assert_eq!(listed.rows.len(), 2);
    assert!(listed.complete);
    assert_eq!(listed.next_page_token, None);
    let s = store.snapshot();
    assert_eq!(s.tab_bindings.len(), 2);
    assert_eq!(s.tab_bindings_for_mission(MISSION_LIVE).len(), 1);
    assert_eq!(s.tab_bindings_for_actor("actor").len(), 2);

    done(store.revoke_bridge_token("tok-1")).await;
    let request: v1::RevokeBridgeTokenRequest = last_decoded(&state, "revoke_bridge_token");
    assert_eq!(request.token_id, "tok-1");
    assert!(store.snapshot().pending.is_empty());
    store.close();
}
