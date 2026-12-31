use super::*;

#[tokio::test]
async fn f707_owner_only_wave4_reads_never_block_paired_device_hydration() {
    let (client, state) = mock_with_state();
    let denied = || ClientError::Unauthorized("owner-only read denied for paired device".into());
    {
        let mut r = state.responses.lock();
        r.list_account_sources = Some(Err(denied()));
        r.get_update_status = Some(Err(denied()));
        r.list_tab_bindings = Some(Err(denied()));
        r.list_thread_read_grants = Some(Err(denied()));
        r.list_imports = Some(Err(denied()));
    }

    let store = started(client).await;
    let s = store.snapshot();
    assert_eq!(s.connection, ConnectionState::Live);
    assert!(!s.missions.is_empty(), "core collections still hydrate");
    assert!(s.account_sources.is_empty());
    assert!(s.update_status.is_none());
    assert!(s.tab_bindings.is_empty());
    assert!(s.thread_read_grants.is_empty());
    assert!(s.import_manifests.is_empty());
    assert_eq!(s.rejected_malformed_events, 0);
    let subs = state.subscribes.lock().clone();
    assert_eq!(
        subs.len(),
        1,
        "no rebase loop on PermissionDenied: {subs:?}"
    );
    for method in [
        "list_account_sources",
        "get_update_status",
        "list_tab_bindings",
        "list_thread_read_grants",
        "list_imports",
    ] {
        assert_eq!(state.call_count(method), 1, "{method} read exactly once");
    }
    store.close();
}

#[tokio::test]
async fn f708_import_transitions_send_the_manifest_cas_revision() {
    let (client, state) = mock_with_state();
    let storage = RecordingStorage::default();
    let store = AkortStore::with_storage(client, scope(), Arc::new(storage.clone()));

    let uncached = ref_of("imports", "imp-9", 0).unwrap();
    let copy = ref_of("projects", "copy-1", 1).unwrap();
    for result in [
        store
            .stage_import(uncached.clone(), v1::DuplicatePolicy::Skip)
            .await,
        store.commit_import(uncached.clone()).await,
        store.cancel_import(uncached.clone()).await,
        store.remove_import(copy.clone(), 0).await,
        store
            .stage_import(
                ref_of("import_manifest", "imp-9", 2).unwrap(),
                v1::DuplicatePolicy::Skip,
            )
            .await,
        store
            .remove_import(ref_of("prs", "copy-1", 1).unwrap(), 2)
            .await,
    ] {
        assert!(
            matches!(result, Err(ClientError::InvalidArgument(_))),
            "{result:?}"
        );
    }
    assert_untouched(&state, &storage, &store);

    done(store.stage_import(
        ref_of("imports", "imp-1", 5).unwrap(),
        v1::DuplicatePolicy::Skip,
    ))
    .await;
    assert_eq!(expected_revision(&state, "stage_import"), 5);
    done(store.commit_import(ref_of("imports", "imp-1", 6).unwrap())).await;
    assert_eq!(expected_revision(&state, "commit_import"), 6);
    done(store.cancel_import(ref_of("imports", "imp-1", 7).unwrap())).await;
    assert_eq!(expected_revision(&state, "cancel_import"), 7);
    done(store.remove_import(copy.clone(), 8)).await;
    assert_eq!(expected_revision(&state, "remove_import"), 8);
    let threads_copy = ref_of("threads", "copy-t", 1).unwrap();
    done(store.remove_import(threads_copy, 8)).await;
    assert_eq!(state.call_count("remove_import"), 2);

    {
        let mut r = state.responses.lock();
        r.list_imports = Some(Ok(v1::ListImportsResponse {
            rows: vec![v1::ImportManifest {
                r#ref: ref_of("imports", "imp-1", 3),
                ..manifest("imp-1")
            }],
            ..Default::default()
        }));
        r.list_import_items = Some(Ok(v1::ListImportItemsResponse {
            rows: vec![v1::ImportItem {
                copy_ref: Some(copy.clone()),
                ..import_item("ii-1", "imp-1")
            }],
            ..Default::default()
        }));
    }
    store.refresh_imports().await.unwrap();
    store
        .import_items(ref_of("imports", "imp-1", 3).unwrap())
        .await
        .unwrap();
    let cached = ref_of("imports", "imp-1", 0).unwrap();
    done(store.stage_import(cached.clone(), v1::DuplicatePolicy::Replace)).await;
    assert_eq!(expected_revision(&state, "stage_import"), 3);
    done(store.commit_import(cached.clone())).await;
    assert_eq!(expected_revision(&state, "commit_import"), 3);
    done(store.cancel_import(cached)).await;
    assert_eq!(expected_revision(&state, "cancel_import"), 3);
    done(store.remove_import(copy, 0)).await;
    assert_eq!(expected_revision(&state, "remove_import"), 3);

    done(store.stage_import(
        ref_of("imports", "imp-1", 9).unwrap(),
        v1::DuplicatePolicy::Skip,
    ))
    .await;
    assert_eq!(
        expected_revision(&state, "stage_import"),
        9,
        "an explicit revision wins over the cache"
    );

    let staged = storage
        .intents
        .lock()
        .iter()
        .filter(|intent| intent.method == "stage_import")
        .map(
            |intent| match Command::decode(&intent.method, &intent.payload) {
                Some(Command::StageImport(request)) => request.meta.unwrap().expected_revision,
                other => panic!("unexpected {other:?}"),
            },
        )
        .collect::<Vec<_>>();
    assert_eq!(staged, [5, 3, 9], "the outbox persists the CAS revision");
    assert!(store.snapshot().pending.is_empty());
    store.close();
}

#[tokio::test]
async fn f709_design_decisions_carry_the_reviewed_revision_after_the_cache_moves() {
    let (client, state) = mock_with_state();
    let store = started(client).await;
    let reviewed = store.snapshot().plan_nodes[NODE_MAP_VIEW].clone();
    assert!(reviewed.structural_revision > 0);
    let reviewed_revision = reviewed.structural_revision;

    let moved = v1::PlanNode {
        revision: reviewed.revision + 1,
        structural_revision: reviewed_revision + 5,
        ..reviewed.clone()
    };
    state.emit(v1::event::Change::PlanNode(moved)).await;
    until(&store, move |s| {
        s.plan_nodes
            .get(NODE_MAP_VIEW)
            .is_some_and(|n| n.structural_revision == reviewed_revision + 5)
    })
    .await;

    done(store.approve_design(NODE_MAP_VIEW, reviewed_revision, 2, &digest())).await;
    assert_eq!(
        expected_revision(&state, "approve_design"),
        reviewed_revision,
        "the owner's reviewed revision, never the newer cached one"
    );
    done(store.revise_design(NODE_MAP_VIEW, reviewed_revision, 2, "tighten spacing")).await;
    assert_eq!(
        expected_revision(&state, "revise_design"),
        reviewed_revision
    );
    done(store.waive_design_gate(NODE_MAP_VIEW, reviewed_revision, "owner approved")).await;
    assert_eq!(
        expected_revision(&state, "waive_design_gate"),
        reviewed_revision
    );
    done(store.attach_design_external(NODE_MAP_VIEW, ".figma/flow", &digest())).await;
    assert_eq!(
        expected_revision(&state, "attach_design"),
        reviewed_revision + 5,
        "an attach is not an owner review and guards the cached structural revision"
    );
    store.close();
}

#[tokio::test]
async fn f710_model_policy_writes_guard_the_policy_revision() {
    let (client, state) = mock_with_state();
    let store = AkortStore::new(client, scope());
    let cached = v1::ModelApprovalPolicy {
        policy_revision: 4,
        ..model_policy("reviewer", MODEL_GPT5)
    };
    state.responses.lock().get_model_approval_policy = Some(Ok(cached.clone()));
    store
        .model_approval_policy("reviewer", MODEL_GPT5)
        .await
        .unwrap();

    let update = v1::ModelApprovalPolicy {
        require_owner_approval: false,
        ..cached.clone()
    };
    done(store.set_model_approval_policy(update.clone())).await;
    assert_eq!(expected_revision(&state, "set_model_approval_policy"), 4);

    done(store.set_model_approval_policy(v1::ModelApprovalPolicy {
        policy_revision: 3,
        ..update.clone()
    }))
    .await;
    assert_eq!(
        expected_revision(&state, "set_model_approval_policy"),
        3,
        "the caller's stale revision is sent as-is so the daemon can reject it"
    );

    let before = state.call_count("set_model_approval_policy");
    assert!(matches!(
        store
            .set_model_approval_policy(v1::ModelApprovalPolicy {
                policy_revision: 0,
                ..update
            })
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert_eq!(state.call_count("set_model_approval_policy"), before);
    store.close();
}

#[tokio::test]
async fn f712_wave4_refreshes_and_hydration_follow_every_page() {
    const ROWS: usize = 55;
    let (client, state) = mock_with_state();
    state.page_size.store(20, Ordering::SeqCst);
    let grants: Vec<_> = (0..ROWS)
        .map(|i| {
            grant(
                &format!("g-{i:03}"),
                THREAD_COORDINATOR,
                &format!("agent-{i}"),
            )
        })
        .collect();
    {
        let mut r = state.responses.lock();
        r.list_thread_read_grants = grants_response(grants.clone());
        r.list_account_sources = Some(Ok(account_sources(
            (0..ROWS)
                .map(|i| account_source(&format!("src-{i:03}"), 1, i as u32))
                .collect(),
        )));
        r.list_imports = Some(Ok(v1::ListImportsResponse {
            rows: (0..ROWS)
                .map(|i| manifest(&format!("imp-{i:03}")))
                .collect(),
            ..Default::default()
        }));
        r.list_tab_bindings = Some(Ok(v1::ListTabBindingsResponse {
            rows: (0..ROWS)
                .map(|i| tab_binding(&format!("tab-{i:03}"), MISSION_LIVE))
                .collect(),
            ..Default::default()
        }));
    }

    let store = started(client).await;
    let s = store.snapshot();
    assert_eq!(s.thread_read_grants.len(), ROWS);
    assert_eq!(s.account_sources.len(), ROWS);
    assert_eq!(s.import_manifests.len(), ROWS);
    assert_eq!(s.tab_bindings.len(), ROWS);
    for method in [
        "list_thread_read_grants",
        "list_account_sources",
        "list_imports",
        "list_tab_bindings",
    ] {
        assert_eq!(state.call_count(method), 3, "{method} pages");
    }
    let tokens = |state: &MockState| {
        state
            .recorded("list_thread_read_grants")
            .iter()
            .map(|payload| {
                decode::<v1::ListThreadReadGrantsRequest>(payload)
                    .window
                    .and_then(|w| w.page)
                    .map(|p| p.page_token)
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(tokens(&state), ["", "20", "40"]);

    let mut remaining = grants;
    remaining.truncate(51);
    state.responses.lock().list_thread_read_grants = grants_response(remaining);
    let listed = store.refresh_thread_read_grants().await.unwrap();
    assert_eq!(listed.rows.len(), 51);
    assert!(listed.complete);
    assert_eq!(listed.next_page_token, None);
    let s = store.snapshot();
    assert_eq!(
        s.thread_read_grants.len(),
        51,
        "a complete refresh replaces"
    );
    assert!(!s.thread_read_grants.contains_key("g-054"));
    assert_eq!(tokens(&state)[3..], ["", "20", "40"]);

    let sources = store.refresh_account_sources().await.unwrap();
    assert_eq!((sources.rows.len(), sources.complete), (ROWS, true));
    let imports = store.refresh_imports().await.unwrap();
    assert_eq!((imports.rows.len(), imports.complete), (ROWS, true));
    let tabs = store.refresh_tab_bindings().await.unwrap();
    assert_eq!((tabs.rows.len(), tabs.complete), (ROWS, true));
    for method in ["list_account_sources", "list_imports", "list_tab_bindings"] {
        assert_eq!(state.call_count(method), 6, "{method} refresh pages");
    }
    store.close();
}

#[tokio::test]
async fn a_policy_refresh_reads_every_page_and_never_goes_back_a_revision() {
    let policy = |id: usize, revision: u64| v1::FallbackPolicy {
        r#ref: Some(v1::Ref {
            kind: "policy".into(),
            id: format!("policy-{id}"),
            revision,
            ..Default::default()
        }),
        scope: Some(v1::fallback_policy::Scope::RoleKey(format!("role-{id}"))),
        ..Default::default()
    };
    let listed = |revision: u64| {
        Some(Ok(v1::ListPoliciesResponse {
            rows: (0..5).map(|id| policy(id, revision)).collect(),
            ..Default::default()
        }))
    };
    let (client, state) = mock_with_state();
    state.page_size.store(2, Ordering::SeqCst);
    let store = AkortStore::new(client, scope());

    state.responses.lock().list_policies = listed(1);
    let release = state.hold_read("list_policies");
    let older = tokio::spawn({
        let store = store.clone();
        async move { store.refresh_policies().await }
    });
    state.wait_for_calls("list_policies", 1).await;

    state.responses.lock().list_policies = listed(2);
    let newer = store.refresh_policies().await.unwrap();
    assert_eq!((newer.rows.len(), newer.complete), (5, true));
    assert_eq!(store.snapshot().policies["policy-4"], policy(4, 2));

    state.responses.lock().list_policies = listed(1);
    release.send(()).unwrap();
    older.await.unwrap().unwrap();
    let snapshot = store.snapshot();
    assert_eq!(snapshot.policies.len(), 5);
    assert!(
        snapshot
            .policies
            .values()
            .all(|p| p.r#ref.as_ref().is_some_and(|r| r.revision == 2)),
        "a late older reply is ignored"
    );
    store.close();
}

#[tokio::test]
async fn f713_an_older_refresh_never_overwrites_a_newer_one() {
    let (client, state) = mock_with_state();
    let store = AkortStore::new(client, scope());
    let active = grant("g-1", THREAD_COORDINATOR, "agent-a");
    let revoked = revoked_grant("g-1", THREAD_COORDINATOR, "agent-a");

    state.responses.lock().list_thread_read_grants = grants_response(vec![active.clone()]);
    let release = state.hold_read("list_thread_read_grants");
    let older = tokio::spawn({
        let store = store.clone();
        async move { store.refresh_thread_read_grants().await }
    });
    state.wait_for_calls("list_thread_read_grants", 1).await;

    state.responses.lock().list_thread_read_grants = grants_response(vec![revoked.clone()]);
    let newer = store.refresh_thread_read_grants().await.unwrap();
    assert_eq!(newer.rows, vec![revoked.clone()]);
    assert!(
        store
            .snapshot()
            .active_thread_read_grants(THREAD_COORDINATOR)
            .is_empty()
    );

    release.send(()).unwrap();
    let older_rows = older.await.unwrap().unwrap();
    assert_eq!(
        older_rows.rows,
        vec![active],
        "the late caller still sees its own rows"
    );
    let s = store.snapshot();
    assert_eq!(
        s.thread_read_grants["g-1"], revoked,
        "the newer refresh wins"
    );
    assert!(s.active_thread_read_grants(THREAD_COORDINATOR).is_empty());
    store.close();
}

#[tokio::test]
async fn f713_a_delayed_snapshot_never_overwrites_a_newer_refresh() {
    let (client, state) = mock_with_state();
    let active = grant("g-1", THREAD_COORDINATOR, "agent-a");
    let revoked = revoked_grant("g-1", THREAD_COORDINATOR, "agent-a");
    state.responses.lock().list_thread_read_grants = grants_response(vec![active]);
    let release = state.hold_read("list_thread_read_grants");

    let store = AkortStore::new(client, scope());
    store.open_environment_interest();
    store.start();
    state.wait_for_calls("list_thread_read_grants", 1).await;

    state.responses.lock().list_thread_read_grants = grants_response(vec![revoked.clone()]);
    store.refresh_thread_read_grants().await.unwrap();
    release.send(()).unwrap();
    let s = until(&store, |s| live(s, "environment")).await;
    assert_eq!(
        s.thread_read_grants["g-1"], revoked,
        "the snapshot cut before the refresh must not resurrect the grant"
    );
    assert!(s.active_thread_read_grants(THREAD_COORDINATOR).is_empty());
    store.close();
}

#[tokio::test]
async fn f713_scoped_interests_merge_instead_of_wiping_grants() {
    let (client, state) = mock_with_state();
    state.responses.lock().list_thread_read_grants = grants_response(vec![
        grant("g-1", THREAD_COORDINATOR, "agent-a"),
        grant("g-2", "thread-other", "agent-b"),
    ]);
    let store = started(client).await;
    assert_eq!(keys(&store.snapshot().thread_read_grants), ["g-1", "g-2"]);

    state.responses.lock().list_thread_read_grants =
        grants_response(vec![grant("g-3", THREAD_COORDINATOR, "agent-c")]);
    for (interest_id, target) in [
        (
            "scoped-mission",
            v1::Target {
                mission_id: Some(MISSION_LIVE.into()),
                ..Default::default()
            },
        ),
        (
            "scoped-thread",
            v1::Target {
                thread_id: Some(THREAD_COORDINATOR.into()),
                ..Default::default()
            },
        ),
    ] {
        store.open_interest(InterestSpec {
            interest_id: interest_id.into(),
            collection: Collection::Missions,
            target,
            filter: String::new(),
            page_size: 0,
        });
    }
    let s = until(&store, |s| {
        live(s, "scoped-mission") && live(s, "scoped-thread")
    })
    .await;
    assert_eq!(
        keys(&s.thread_read_grants),
        ["g-1", "g-2", "g-3"],
        "a scoped listing is partial and merges"
    );

    store.refresh_thread_read_grants().await.unwrap();
    assert_eq!(
        keys(&store.snapshot().thread_read_grants),
        ["g-3"],
        "an unscoped complete refresh stays authoritative"
    );
    store.close();
}

#[tokio::test]
async fn f721_update_scope_needs_an_explicit_or_cached_mission() {
    let (client, state) = mock_with_state();
    let storage = RecordingStorage::default();
    let store = AkortStore::with_storage(client, scope(), Arc::new(storage.clone()));
    let patch = || v1::LeadScopePatch {
        objective: Some("Ship the map".into()),
        ..Default::default()
    };
    assert!(
        store
            .snapshot()
            .agent_mission(AGENT_LOCATION_STREAM)
            .is_none()
    );
    assert!(matches!(
        store
            .update_scope(AGENT_LOCATION_STREAM, "", 2, patch())
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&state, &storage, &store);

    done(store.update_scope(AGENT_LOCATION_STREAM, MISSION_SEARCH, 2, patch())).await;
    let request: v1::UpdateScopeRequest = last_decoded(&state, "update_scope");
    let meta = request.meta.unwrap();
    assert_eq!(meta.expected_revision, 2);
    let scope_target = meta.target.unwrap();
    assert_eq!(scope_target.mission_id.as_deref(), Some(MISSION_SEARCH));
    assert_eq!(
        scope_target.entity_id.as_deref(),
        Some(AGENT_LOCATION_STREAM)
    );
    store.close();

    let (client, state) = mock_with_state();
    let store = AkortStore::new(client, scope());
    store.open_interest(InterestSpec {
        interest_id: "tree-live".into(),
        collection: Collection::Agents,
        target: v1::Target {
            mission_id: Some(MISSION_LIVE.into()),
            entity_id: Some(AGENT_COORDINATOR.into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 200,
    });
    store.open_environment_interest();
    store.start();
    let s = until(&store, |s| live(s, "tree-live") && live(s, "environment")).await;
    assert_eq!(
        s.agent_mission(AGENT_LOCATION_STREAM).as_deref(),
        Some(MISSION_LIVE)
    );
    done(store.update_scope(AGENT_LOCATION_STREAM, "", 2, patch())).await;
    let request: v1::UpdateScopeRequest = last_decoded(&state, "update_scope");
    assert_eq!(
        request.meta.unwrap().target.unwrap().mission_id.as_deref(),
        Some(MISSION_LIVE),
        "falls back to the cached agent ancestry"
    );
    store.close();
}
