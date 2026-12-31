use super::*;

#[tokio::test]
async fn wave4_hydration_populates_all_collections() {
    let (client, state) = mock_with_state();
    {
        let mut r = state.responses.lock();
        r.list_account_sources = Some(Ok(account_sources(vec![
            account_source("src-1", 1, 0),
            account_source("src-2", 1, 1),
        ])));
        r.list_imports = Some(Ok(v1::ListImportsResponse {
            rows: vec![manifest("imp-1")],
            ..Default::default()
        }));
        r.list_thread_read_grants = Some(Ok(v1::ListThreadReadGrantsResponse {
            rows: vec![grant("g-1", THREAD_COORDINATOR, "agent-a")],
            ..Default::default()
        }));
        r.get_update_status = Some(Ok(update_status()));
        r.list_tab_bindings = Some(Ok(v1::ListTabBindingsResponse {
            rows: vec![tab_binding("tab-1", MISSION_LIVE)],
            ..Default::default()
        }));
    }

    let store = started(client).await;
    let s = store.snapshot();
    assert_eq!(s.account_sources.len(), 2);
    assert_eq!(
        s.account_sources_for_harness("claude")
            .iter()
            .map(|source| source.r#ref.as_ref().unwrap().id.as_str())
            .collect::<Vec<_>>(),
        ["src-1", "src-2"]
    );
    assert_eq!(s.import_manifests.len(), 1);
    assert_eq!(s.import_manifests["imp-1"].item_count, 2);
    assert_eq!(s.thread_read_grants.len(), 1);
    assert_eq!(
        s.active_thread_read_grants(THREAD_COORDINATOR)
            .first()
            .unwrap()
            .grantee_id,
        "agent-a"
    );
    let status = s.update_status().expect("update status hydrated");
    assert_eq!(status.current_version, "1.0.0");
    assert_eq!(s.update_phase(), Some(v1::UpdatePhase::Available));
    assert!(s.has_available_update());
    assert!(!s.has_staged_update());
    assert_eq!(s.tab_bindings.len(), 1);
    assert_eq!(s.tab_bindings_for_mission(MISSION_LIVE).len(), 1);
    assert_eq!(s.rejected_malformed_events, 0);
    for method in [
        "list_account_sources",
        "list_imports",
        "list_thread_read_grants",
        "get_update_status",
        "list_tab_bindings",
    ] {
        assert_eq!(state.call_count(method), 1, "{method}");
    }
    store.close();
}

#[tokio::test]
async fn wave4_hydration_treats_owner_only_reads_as_absent() {
    let (client, state) = mock_with_state();
    let denied = || ClientError::Unauthorized("owner only".into());
    {
        let mut r = state.responses.lock();
        r.list_account_sources = Some(Err(denied()));
        r.list_imports = Some(Err(denied()));
        r.list_thread_read_grants = Some(Err(denied()));
        r.get_update_status = Some(Err(denied()));
        r.list_tab_bindings = Some(Err(denied()));
    }

    let store = started(client).await;
    let s = store.snapshot();
    assert_eq!(s.connection, ConnectionState::Live);
    assert_eq!(s.provider_listing, ProviderListing::Denied);
    assert!(s.account_sources.is_empty());
    assert!(s.import_manifests.is_empty());
    assert!(s.thread_read_grants.is_empty());
    assert!(s.update_status.is_none());
    assert!(s.tab_bindings.is_empty());
    assert_eq!(s.rejected_malformed_events, 0);
    store.close();
}

/// The first load must fail and start over instead of going live without the rows.
async fn assert_hydration_rebases(
    what: &str,
    method: &str,
    answer: impl FnOnce(&mut MockResponses),
) {
    let (client, state) = mock_with_state();
    answer(&mut state.responses.lock());
    state.silent_resubscribe.store(true, Ordering::SeqCst);
    let store = AkortStore::new(client, scope());
    store.open_environment_interest();
    store.start();
    state.wait_for_subscribes(2).await;
    let subs = state.subscribes.lock().clone();
    assert_eq!(subs.len(), 2, "{what}");
    assert_eq!(subs[1].generation, subs[0].generation + 1, "{what}");
    let s = store.snapshot();
    assert!(!live(&s, "environment"), "{what} must not silently succeed");
    assert_eq!(s.connection, ConnectionState::Live);
    assert_eq!(state.call_count(method), 1, "{what}");
    store.close();
}

#[tokio::test]
async fn wave4_hydration_rebases_on_real_errors() {
    for error in [
        ClientError::Transport("offline".into()),
        ClientError::NotFound("gone".into()),
    ] {
        assert_hydration_rebases(&format!("{error:?}"), "list_imports", |r| {
            r.list_imports = Some(Err(error));
        })
        .await;
    }
}

/// The load must fail for good, name its reason, and not be asked for again on this stream.
async fn assert_hydration_fails(
    what: &str,
    method: &str,
    reason: &str,
    answer: impl FnOnce(&mut MockResponses),
) {
    let (client, state) = mock_with_state();
    answer(&mut state.responses.lock());
    let store = AkortStore::new(client, scope());
    store.open_environment_interest();
    store.start();
    let s = until(&store, |s| {
        s.interest("environment")
            .is_some_and(|i| matches!(i.phase, InterestPhase::Failed(_)))
    })
    .await;
    let InterestPhase::Failed(shown) = &s.interest("environment").unwrap().phase else {
        unreachable!("just matched");
    };
    assert!(shown.contains(reason), "{what}: {shown}");
    assert_eq!(s.connection, ConnectionState::Live, "{what}");
    assert_eq!(state.subscribes.lock().len(), 1, "{what}");
    assert_eq!(state.call_count(method), 1, "{what}");
    store.close();
}

#[tokio::test]
async fn wave4_hydration_fails_on_a_read_the_host_does_not_serve() {
    macro_rules! unserved {
            ($( $method:ident ),*) => {
                $(
                    let method = stringify!($method);
                    assert_hydration_fails(method, method, "not served", |r| {
                        r.$method = Some(Err(ClientError::IncompatibleProtocol("not served".into())));
                    })
                    .await;
                )*
            };
        }
    unserved!(
        list_project_records,
        list_imports,
        list_thread_read_grants,
        list_account_sources,
        get_update_status,
        list_tab_bindings,
        list_scheduled_tasks
    );
    assert_hydration_fails(
        "no providers",
        "list_account_sources",
        "no providers",
        |r| {
            r.list_account_sources = Some(Ok(v1::ListAccountSourcesResponse::default()));
        },
    )
    .await;
}

#[tokio::test]
async fn wave4_hydration_rejects_malformed_and_oversized_rows() {
    let (client, state) = mock_with_state();
    let mut bad_source = account_source("bad", 1, 0);
    bad_source.harness_key = "nope".into();
    let mut oversized_manifest = manifest("huge");
    oversized_manifest.source_ref = ref_of("imports", &"s".repeat(1200), 1);
    let bad_grant = v1::ThreadReadGrant {
        r#ref: ref_of("thread_read_grant", "bad-grant", 1),
        thread_id: String::new(),
        grantee_id: "agent-a".into(),
        grantee_kind: Some(v1::ThreadReadGranteeKind::Agent as i32),
        ..Default::default()
    };
    let mut bad_binding = tab_binding("bad-tab", MISSION_LIVE);
    bad_binding.attachment = None;
    let mut oversized_status = update_status();
    oversized_status.last_error = Some("e".repeat(20_000));
    {
        let mut r = state.responses.lock();
        r.list_account_sources = Some(Ok(account_sources(vec![
            account_source("src-ok", 1, 0),
            bad_source,
        ])));
        r.list_imports = Some(Ok(v1::ListImportsResponse {
            rows: vec![manifest("imp-ok"), oversized_manifest],
            ..Default::default()
        }));
        r.list_thread_read_grants = Some(Ok(v1::ListThreadReadGrantsResponse {
            rows: vec![grant("g-ok", THREAD_COORDINATOR, "agent-a"), bad_grant],
            ..Default::default()
        }));
        r.get_update_status = Some(Ok(oversized_status));
        r.list_tab_bindings = Some(Ok(v1::ListTabBindingsResponse {
            rows: vec![tab_binding("tab-ok", MISSION_LIVE), bad_binding],
            ..Default::default()
        }));
    }

    let store = started(client).await;
    let s = store.snapshot();
    assert_eq!(s.rejected_malformed_events, 5);
    assert_eq!(
        s.account_sources
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["src-ok"]
    );
    assert_eq!(
        s.import_manifests
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["imp-ok"]
    );
    assert_eq!(
        s.thread_read_grants
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["g-ok"]
    );
    assert_eq!(
        s.tab_bindings
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["tab-ok"]
    );
    assert!(s.update_status.is_none());
    store.close();
}
