use super::*;

#[tokio::test]
async fn f712_grant_refresh_stops_at_the_row_cap_and_resumes_from_its_token() {
    const MAX: usize = akort_client::MAX_THREAD_READ_GRANTS;
    let grants = many_grants(MAX + 76);
    let (client, state) = mock_with_state();
    state.page_size.store(64, Ordering::SeqCst);
    state.responses.lock().list_thread_read_grants = grants_response(grants.clone());
    let store = AkortStore::new(client, scope());

    let first = store.refresh_thread_read_grants().await.unwrap();
    assert_eq!(first.rows.len(), MAX, "never more than the row cap");
    assert_eq!(first.rows[..], grants[..MAX]);
    assert!(!first.complete);
    let token = first.next_page_token.clone().expect("a resumable token");
    assert_eq!(token, MAX.to_string());
    let first_calls = state.call_count("list_thread_read_grants");
    assert!(store.snapshot().thread_read_grants.len() <= MAX);

    let rest = store.refresh_thread_read_grants_from(&token).await.unwrap();
    assert_eq!(
        rest.rows[..],
        grants[MAX..],
        "the resumed read fetches the rest"
    );
    assert!(rest.complete);
    assert_eq!(rest.next_page_token, None);
    assert_eq!(grant_page_tokens(&state)[first_calls], token);
    assert!(store.snapshot().thread_read_grants.len() <= MAX);
    store.close();
}

#[tokio::test]
async fn f712_an_overfull_grant_page_is_truncated_to_the_row_cap() {
    const MAX: usize = akort_client::MAX_THREAD_READ_GRANTS;
    let grants = many_grants(MAX + 76);
    let (client, state) = mock_with_state();
    state.responses.lock().list_thread_read_grants = grants_response(grants.clone());
    let store = AkortStore::new(client, scope());

    let listed = store.refresh_thread_read_grants().await.unwrap();
    assert_eq!(state.call_count("list_thread_read_grants"), 1);
    assert_eq!(listed.rows[..], grants[..MAX], "the peer ignored page_size");
    assert!(!listed.complete);
    assert_eq!(
        listed.next_page_token, None,
        "no token resumes after rows the peer sent past the cap"
    );
    assert_eq!(store.snapshot().thread_read_grants.len(), MAX);
    store.close();
}

#[tokio::test]
async fn f713_a_scoped_read_never_suppresses_the_in_flight_initial_global_snapshot() {
    let (client, state) = mock_with_state();
    let newer = v1::ThreadReadGrant {
        r#ref: ref_of("thread_read_grant", "g-1", 2),
        granted_by: "principal-newer".into(),
        ..grant("g-1", THREAD_COORDINATOR, "agent-a")
    };
    let scoped_only = grant("g-4", THREAD_COORDINATOR, "agent-d");
    state.responses.lock().list_thread_read_grants = grants_response(vec![
        grant("g-1", THREAD_COORDINATOR, "agent-a"),
        grant("g-2", THREAD_COORDINATOR, "agent-b"),
        grant("g-3", "thread-other", "agent-c"),
    ]);
    let release = state.hold_read("list_thread_read_grants");
    let store = AkortStore::new(client, scope());
    store.open_environment_interest();
    store.start();
    state.wait_for_calls("list_thread_read_grants", 1).await;

    state.responses.lock().list_thread_read_grants =
        grants_response(vec![newer.clone(), scoped_only.clone()]);
    store.open_interest(InterestSpec {
        interest_id: "scoped-mission".into(),
        collection: Collection::Missions,
        target: v1::Target {
            mission_id: Some(MISSION_LIVE.into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 0,
    });
    let s = until(&store, |s| live(s, "scoped-mission")).await;
    assert!(
        !live(&s, "environment"),
        "the global snapshot is still held"
    );
    assert_eq!(keys(&s.thread_read_grants), ["g-1", "g-4"]);

    release.send(()).unwrap();
    let s = until(&store, |s| live(s, "environment")).await;
    assert_eq!(
        keys(&s.thread_read_grants),
        ["g-1", "g-2", "g-3", "g-4"],
        "the delayed global snapshot installs global grants without dropping a brand-new grant confirmed by a newer scoped read"
    );
    assert_eq!(
        s.thread_read_grants["g-1"], newer,
        "the newer scoped revision survives the older global snapshot"
    );
    assert_eq!(
        s.thread_read_grants["g-4"], scoped_only,
        "the grant present only in the newer scoped read survives the delayed global snapshot"
    );

    // A later global refresh issued after the scoped read still authoritatively replaces.
    state.responses.lock().list_thread_read_grants = grants_response(vec![
        newer.clone(),
        grant("g-2", THREAD_COORDINATOR, "agent-b"),
    ]);
    let refreshed = store.refresh_thread_read_grants().await.unwrap();
    assert!(refreshed.complete);
    assert_eq!(
        keys(&store.snapshot().thread_read_grants),
        ["g-1", "g-2"],
        "a newer global refresh still removes server-deleted grants"
    );
    store.close();
}

#[tokio::test]
async fn f728_a_model_approval_without_a_primary_model_reaches_needs_you() {
    let (client, state) = mock_with_state();
    let store = started(client).await;
    let rejected = store.snapshot().rejected_malformed_events;
    let body = v1::ModelApprovalBody {
        role_key: "reviewer".into(),
        primary_model: String::new(),
        binding: Some(model_binding()),
    };
    state
        .emit(v1::event::Change::OwnerRequest(v1::OwnerRequest {
            r#ref: ref_of("owner_request", "req-f728", 1),
            blocking: true,
            body: Some(v1::owner_request::Body::ModelApproval(body.clone())),
            ..Default::default()
        }))
        .await;
    let s = until(&store, move |s| {
        s.requests.contains_key("req-f728") || s.rejected_malformed_events > rejected
    })
    .await;
    assert_eq!(
        s.rejected_malformed_events, rejected,
        "the request is admitted"
    );
    let approvals = s.open_model_approvals();
    let (_, found) = approvals
        .iter()
        .find(|(req, _)| req.r#ref.as_ref().is_some_and(|r| r.id == "req-f728"))
        .expect("listed in open model approvals");
    assert_eq!(*found, &body);
    store.close();
}

async fn superseded_malformed_read_fails<T: Send + 'static>(
    store: &AkortStore,
    state: &MockState,
    method: &str,
    read: impl Fn(&AkortStore) -> Rpc<T>,
    respond: impl Fn(&mut MockResponses, bool),
) -> T {
    respond(&mut state.responses.lock(), false);
    let release = state.hold_read(method);
    let calls = state.call_count(method);
    let older = tokio::spawn(read(store));
    state.wait_for_calls(method, calls + 1).await;

    respond(&mut state.responses.lock(), true);
    let newer = read(store)
        .await
        .unwrap_or_else(|e| panic!("{method}: {e:?}"));
    let rejected = store.snapshot().rejected_malformed_events;
    release.send(()).unwrap();
    let older = older.await.unwrap();
    assert!(
        matches!(older, Err(ClientError::InvalidArgument(_))),
        "{method}: a superseded malformed read still fails"
    );
    assert_eq!(
        store.snapshot().rejected_malformed_events,
        rejected + 1,
        "{method}: and is still counted"
    );
    newer
}

#[tokio::test]
async fn f729_superseded_malformed_reads_still_fail_and_count() {
    let (client, state) = mock_with_state();
    let store = AkortStore::new(client, scope());

    let gate = design_gate(NODE_MAP_VIEW, &design_artifact(NODE_MAP_VIEW, "art-1", 2));
    let valid = gate.clone();
    let newer = superseded_malformed_read_fails(
        &store,
        &state,
        "get_design_gate",
        |store| store.design_gate(NODE_MAP_VIEW),
        move |r, ok| {
            r.get_design_gate = Some(Ok(v1::DesignGate {
                state: if ok { gate.state } else { Some(999) },
                ..gate.clone()
            }));
        },
    )
    .await;
    assert_eq!(newer, valid);
    assert_eq!(store.snapshot().design_gate(NODE_MAP_VIEW), Some(&valid));

    let policy = model_policy("reviewer", MODEL_GPT5);
    let valid = policy.clone();
    let newer = superseded_malformed_read_fails(
        &store,
        &state,
        "get_model_approval_policy",
        |store| store.model_approval_policy("reviewer", MODEL_GPT5),
        move |r, ok| {
            r.get_model_approval_policy = Some(Ok(v1::ModelApprovalPolicy {
                role_key: if ok {
                    policy.role_key.clone()
                } else {
                    "r".repeat(2 * akort_client::MAX_MODEL_APPROVAL_POLICY_ROW_BYTES)
                },
                ..policy.clone()
            }));
        },
    )
    .await;
    assert_eq!(newer, valid);
    assert_eq!(
        store.snapshot().model_approval_policies[&("reviewer".into(), MODEL_GPT5.into())],
        valid
    );

    let newer = superseded_malformed_read_fails(
        &store,
        &state,
        "get_update_status",
        |store| store.refresh_update_status(),
        |r, ok| {
            let mut status = update_status();
            if !ok {
                status.last_error = Some("e".repeat(20_000));
            }
            r.get_update_status = Some(Ok(status));
        },
    )
    .await;
    assert_eq!(newer, update_status());
    assert_eq!(store.snapshot().update_status(), Some(&update_status()));
    store.close();
}

#[tokio::test]
async fn f730_an_in_flight_guide_read_never_clears_a_later_invalidation() {
    let (client, state) = mock_with_state();
    let store = started(client).await;
    let guide = |id: &str| {
        Some(Ok(v1::ListReviewGuideResponse {
            rows: vec![guide_entry(id, PR_248, 1)],
            ..Default::default()
        }))
    };
    state.responses.lock().list_review_guide = guide("g-stale");
    let release = state.hold_read("list_review_guide");
    let calls = state.call_count("list_review_guide");
    let in_flight = tokio::spawn({
        let store = store.clone();
        async move { store.review_guide(PR_248).await }
    });
    state.wait_for_calls("list_review_guide", calls + 1).await;

    state
        .emit(v1::event::Change::Invalidated(v1::Ref {
            kind: "guides".into(),
            id: format!("guide-{PR_248}-0000"),
            revision: 1,
            environment_id: String::new(),
        }))
        .await;
    until(&store, |s| s.is_pr_guide_stale(PR_248)).await;
    release.send(()).unwrap();
    let listed = in_flight.await.unwrap().unwrap();
    assert_eq!(listed.rows.len(), 1, "the caller still sees its own rows");
    let s = store.snapshot();
    assert!(s.pr_guide(PR_248).is_empty(), "stale rows never land");
    assert!(
        s.is_pr_guide_stale(PR_248),
        "the read issued before the invalidation keeps the stale mark"
    );

    state.responses.lock().list_review_guide = guide("g-fresh");
    let fresh = store.review_guide(PR_248).await.unwrap();
    assert!(fresh.complete);
    let s = store.snapshot();
    assert!(
        !s.is_pr_guide_stale(PR_248),
        "a read issued after it clears the mark"
    );
    assert_eq!(
        s.pr_guide(PR_248)
            .iter()
            .map(|e| e.r#ref.as_ref().unwrap().id.as_str())
            .collect::<Vec<_>>(),
        ["g-fresh"]
    );
    store.close();
}
