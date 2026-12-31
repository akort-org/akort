use super::*;

#[tokio::test]
async fn pr_checks_snapshot_pages_and_filters_to_the_scoped_pr() {
    let (client, state) = mock_with_state();
    state.page_size.store(2, Ordering::SeqCst);
    let mut malformed = pr_check("c-bad", PR_248, "", 1);
    malformed.status = None;
    state.responses.lock().list_pr_checks = Some(Ok(v1::ListPrChecksResponse {
        rows: vec![
            pr_check("c-3", PR_248, "lint", 1),
            pr_check("c-1", PR_248, "build", 1),
            pr_check("c-2", PR_248, "build", 1),
            malformed,
            pr_check("c-x", PR_193, "foreign", 1),
            pr_check("c-4", PR_248, "test", 1),
        ],
        ..Default::default()
    }));
    let store = started(client).await;
    store.open_interest(InterestSpec {
        interest_id: "checks".into(),
        collection: Collection::PrChecks,
        target: v1::Target {
            entity_id: Some(PR_248.into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 2,
    });
    let s = until(&store, |s| live(s, "checks")).await;
    assert_eq!(
        page_tokens(&state, "list_pr_checks", |r: v1::ListPrChecksRequest| r
            .window),
        ["", "2", "4"]
    );
    let requests: Vec<v1::ListPrChecksRequest> = state
        .recorded("list_pr_checks")
        .iter()
        .map(|p| decode(p))
        .collect();
    assert!(requests.iter().all(|r| r.pr_id == PR_248));
    assert_eq!(
        ids(&s.pr_checks(PR_248), |c| rid_of(&c.r#ref)),
        ["c-1", "c-2", "c-3", "c-4"],
        "sorted by name then id"
    );
    assert!(s.pr_checks(PR_193).is_empty());
    assert_eq!(
        s.rejected_malformed_events, 2,
        "malformed and foreign rows are counted"
    );

    store.open_interest(InterestSpec {
        interest_id: "checks-all".into(),
        collection: Collection::PrChecks,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 2,
    });
    let s = until(&store, |s| live(s, "checks-all")).await;
    let unscoped: v1::ListPrChecksRequest = last_decoded(&state, "list_pr_checks");
    assert_eq!(unscoped.pr_id, "", "an unscoped interest lists every PR");
    assert_eq!(
        s.pr_checks(PR_193).len(),
        1,
        "the unscoped listing keeps every PR"
    );
    store.close();
}

#[tokio::test]
async fn pr_checks_refresh_replaces_merges_and_keeps_newer_rows() {
    let (client, state) = mock_with_state();
    state.page_size.store(2, Ordering::SeqCst);
    let set = |rows: Vec<v1::PrCheck>| {
        state.responses.lock().list_pr_checks = Some(Ok(v1::ListPrChecksResponse {
            rows,
            ..Default::default()
        }));
    };
    let store = started(client).await;
    set(vec![
        pr_check("c-1", PR_248, "a", 5),
        pr_check("c-2", PR_248, "b", 1),
        pr_check("c-3", PR_248, "c", 1),
        pr_check("c-4", PR_248, "d", 1),
        pr_check("c-9", PR_193, "other", 1),
    ]);
    let listed = store.pr_checks(PR_248).await.unwrap();
    assert!(listed.complete);
    assert_eq!(listed.rows.len(), 4, "rows of other PRs are filtered out");
    assert_eq!(store.snapshot().pr_checks(PR_248).len(), 4);
    assert!(store.snapshot().pr_checks(PR_193).is_empty());
    assert_eq!(store.snapshot().rejected_malformed_events, 1);

    let seeded = vec![pr_check("c-9", PR_193, "other", 1)];
    set(seeded);
    store.pr_checks(PR_193).await.unwrap();

    set(vec![
        pr_check("c-1", PR_248, "a", 3),
        pr_check("c-2", PR_248, "b", 2),
        pr_check("c-5", PR_248, "e", 1),
    ]);
    let listed = store.pr_checks(PR_248).await.unwrap();
    assert!(listed.complete && listed.next_page_token.is_none());
    let s = store.snapshot();
    assert_eq!(
        ids(&s.pr_checks(PR_248), |c| rid_of(&c.r#ref)),
        ["c-1", "c-2", "c-5"],
        "a complete first page drops what the peer dropped"
    );
    assert_eq!(
        s.pr_checks
            .get("c-1")
            .map(|c| c.r#ref.as_ref().unwrap().revision),
        Some(5),
        "an older listed revision never regresses a newer cached row"
    );
    assert_eq!(s.pr_checks(PR_193).len(), 1, "another PR's rows stay");

    set(vec![
        pr_check("c-1", PR_248, "a", 5),
        pr_check("c-2", PR_248, "b", 2),
        pr_check("c-5", PR_248, "e", 1),
        pr_check("c-6", PR_248, "f", 1),
    ]);
    let tail = store.pr_checks_from(PR_248, "2").await.unwrap();
    assert_eq!(
        ids(&tail.rows.iter().collect::<Vec<_>>(), |c| rid_of(&c.r#ref)),
        ["c-5", "c-6"]
    );
    assert_eq!(
        ids(&store.snapshot().pr_checks(PR_248), |c| rid_of(&c.r#ref)),
        ["c-1", "c-2", "c-5", "c-6"],
        "a continuation page merges"
    );

    assert!(store.pr_checks("").await.is_err());
    assert!(store.pr_checks_from("", "2").await.is_err());
    state.responses.lock().list_pr_checks = Some(Err(ClientError::Transport("down".into())));
    assert!(store.pr_checks(PR_248).await.is_err());
    assert_eq!(
        store.snapshot().pr_checks(PR_248).len(),
        4,
        "a failed read keeps the cache"
    );

    state.emit(deleted("pr_check", "c-2")).await;
    let s = until(&store, |s| s.pr_checks(PR_248).len() == 3).await;
    assert_eq!(
        ids(&s.pr_checks(PR_248), |c| rid_of(&c.r#ref)),
        ["c-1", "c-5", "c-6"]
    );
    state.emit(deleted("pr_checks", "c-1")).await;
    until(&store, |s| s.pr_checks(PR_248).len() == 2).await;
    store.close();
}

fn set_pr_checks(state: &MockState, rows: Vec<v1::PrCheck>) {
    state.responses.lock().list_pr_checks = Some(Ok(v1::ListPrChecksResponse {
        rows,
        ..Default::default()
    }));
}

fn pr_check_ids(store: &AkortStore, pr_id: &str) -> Vec<String> {
    let snapshot = store.snapshot();
    ids(&snapshot.pr_checks(pr_id), |c| rid_of(&c.r#ref))
        .into_iter()
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn an_older_scoped_refresh_cannot_drop_rows_a_newer_global_snapshot_added() {
    let (client, state) = mock_with_state();
    let store = started(client).await;
    set_pr_checks(&state, vec![pr_check("c-1", PR_248, "a", 1)]);
    let release = state.hold_read("list_pr_checks");
    let calls = state.call_count("list_pr_checks");
    let older = tokio::spawn(store.pr_checks(PR_248));
    state.wait_for_calls("list_pr_checks", calls + 1).await;

    set_pr_checks(
        &state,
        vec![
            pr_check("c-1", PR_248, "a", 1),
            pr_check("c-2", PR_248, "b", 1),
        ],
    );
    store.open_interest(InterestSpec {
        interest_id: "checks-all".into(),
        collection: Collection::PrChecks,
        target: v1::Target::default(),
        filter: String::new(),
        page_size: 0,
    });
    until(&store, |s| live(s, "checks-all")).await;
    assert_eq!(pr_check_ids(&store, PR_248), ["c-1", "c-2"]);

    release.send(()).unwrap();
    let stale = older.await.unwrap().unwrap();
    assert_eq!(stale.rows.len(), 1, "the older read returns what it read");
    assert_eq!(
        pr_check_ids(&store, PR_248),
        ["c-1", "c-2"],
        "the older scoped read never lands over the newer global snapshot"
    );
    store.close();
}

#[tokio::test]
async fn an_older_scoped_refresh_cannot_overwrite_a_newer_one_of_the_same_scope() {
    let (client, state) = mock_with_state();
    let store = started(client).await;
    set_pr_checks(&state, vec![pr_check("c-1", PR_248, "a", 1)]);
    let release = state.hold_read("list_pr_checks");
    let calls = state.call_count("list_pr_checks");
    let older = tokio::spawn(store.pr_checks(PR_248));
    state.wait_for_calls("list_pr_checks", calls + 1).await;

    set_pr_checks(
        &state,
        vec![
            pr_check("c-1", PR_248, "a", 1),
            pr_check("c-2", PR_248, "b", 1),
        ],
    );
    store.pr_checks(PR_248).await.unwrap();
    assert_eq!(pr_check_ids(&store, PR_248), ["c-1", "c-2"]);

    release.send(()).unwrap();
    older.await.unwrap().unwrap();
    assert_eq!(
        pr_check_ids(&store, PR_248),
        ["c-1", "c-2"],
        "the older scoped read never lands over the newer one"
    );
    store.close();
}

#[tokio::test]
async fn pr_threads_and_changes_snapshot_refresh_and_delete() {
    let (client, state) = mock_with_state();
    state.page_size.store(2, Ordering::SeqCst);
    {
        let mut r = state.responses.lock();
        r.list_threads = Some(Ok(v1::ListThreadsResponse {
            rows: vec![
                pr_thread("t-3", PR_248, 1),
                pr_thread("t-1", PR_248, 1),
                pr_thread("t-2", PR_248, 1),
                pr_thread("t-x", PR_193, 1),
            ],
            ..Default::default()
        }));
        r.list_changes = Some(Ok(v1::ListChangesResponse {
            rows: vec![
                changed_file("f-1", PR_248, "src/z.rs", 1),
                changed_file("f-2", PR_248, "src/a.rs", 1),
                changed_file("f-3", PR_248, "src/a.rs", 1),
                changed_file("f-x", PR_193, "src/other.rs", 1),
            ],
            ..Default::default()
        }));
    }
    let store = started(client).await;
    for (id, collection) in [
        ("threads", Collection::PrThreads),
        ("changes", Collection::PrChanges),
    ] {
        store.open_interest(InterestSpec {
            interest_id: id.into(),
            collection,
            target: v1::Target {
                entity_id: Some(PR_248.into()),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 2,
        });
    }
    let s = until(&store, |s| live(s, "threads") && live(s, "changes")).await;
    assert_eq!(
        page_tokens(&state, "list_threads", |r: v1::ListThreadsRequest| r.window),
        ["", "2"]
    );
    assert_eq!(
        page_tokens(&state, "list_changes", |r: v1::ListChangesRequest| r.window),
        ["", "2"]
    );
    assert_eq!(
        ids(&s.pr_threads(PR_248), |t| rid_of(&t.r#ref)),
        ["t-1", "t-2", "t-3"]
    );
    assert_eq!(
        ids(&s.pr_changes(PR_248), |f| rid_of(&f.r#ref)),
        ["f-2", "f-3", "f-1"],
        "sorted by path then id"
    );
    assert_eq!(s.rejected_malformed_events, 2);

    state.responses.lock().list_threads = Some(Ok(v1::ListThreadsResponse {
        rows: vec![pr_thread("t-2", PR_248, 2), pr_thread("t-4", PR_248, 1)],
        ..Default::default()
    }));
    let listed = store.pr_threads(PR_248).await.unwrap();
    assert!(listed.complete);
    assert_eq!(
        ids(&store.snapshot().pr_threads(PR_248), |t| rid_of(&t.r#ref)),
        ["t-2", "t-4"]
    );
    state.responses.lock().list_threads = Some(Ok(v1::ListThreadsResponse {
        rows: vec![
            pr_thread("t-5", PR_248, 1),
            pr_thread("t-6", PR_248, 1),
            pr_thread("t-7", PR_248, 1),
        ],
        ..Default::default()
    }));
    store.pr_threads_from(PR_248, "2").await.unwrap();
    assert_eq!(
        ids(&store.snapshot().pr_threads(PR_248), |t| rid_of(&t.r#ref)),
        ["t-2", "t-4", "t-7"]
    );

    state.responses.lock().list_changes = Some(Ok(v1::ListChangesResponse {
        rows: vec![
            changed_file("f-1", PR_248, "src/z.rs", 2),
            changed_file("f-bad", PR_248, "", 1),
        ],
        ..Default::default()
    }));
    let listed = store.pr_changes(PR_248).await.unwrap();
    assert_eq!(listed.rows.len(), 1, "the malformed file is dropped");
    let s = store.snapshot();
    assert_eq!(ids(&s.pr_changes(PR_248), |f| rid_of(&f.r#ref)), ["f-1"]);
    assert_eq!(s.rejected_malformed_events, 3);
    state.responses.lock().list_changes = Some(Ok(v1::ListChangesResponse {
        rows: vec![
            changed_file("f-0", PR_248, "src/a.rs", 1),
            changed_file("f-9", PR_248, "src/b.rs", 1),
            changed_file("f-8", PR_248, "src/c.rs", 1),
        ],
        ..Default::default()
    }));
    store.pr_changes_from(PR_248, "2").await.unwrap();
    assert_eq!(
        ids(&store.snapshot().pr_changes(PR_248), |f| rid_of(&f.r#ref)),
        ["f-8", "f-1"]
    );

    state.emit(deleted("review_thread", "t-2")).await;
    state.emit(deleted("pr_change", "f-1")).await;
    let s = until(&store, |s| {
        s.pr_threads(PR_248).len() == 2 && s.pr_changes(PR_248).len() == 1
    })
    .await;
    assert_eq!(ids(&s.pr_changes(PR_248), |f| rid_of(&f.r#ref)), ["f-8"]);
    assert!(store.pr_threads("").await.is_err());
    assert!(store.pr_changes_from("", "2").await.is_err());
    store.close();
}

#[tokio::test]
async fn pr_hunks_and_markers_snapshot_refresh_and_delete() {
    let (client, state) = mock_with_state();
    state.page_size.store(2, Ordering::SeqCst);
    {
        let mut r = state.responses.lock();
        r.list_hunks = Some(Ok(v1::ListHunksResponse {
            rows: vec![
                hunk("h-3", "file-1", 2, 1),
                hunk("h-1", "file-1", 0, 1),
                hunk("h-2", "file-1", 0, 1),
                hunk("h-x", "file-2", 0, 1),
            ],
            ..Default::default()
        }));
        r.list_markers = Some(Ok(v1::ListMarkersResponse {
            rows: vec![
                marker("m-3", THREAD_COORDINATOR, 2, 1),
                marker("m-1", THREAD_COORDINATOR, 1, 1),
                marker("m-2", THREAD_COORDINATOR, 1, 1),
                marker("m-x", "thread-other", 1, 1),
            ],
            ..Default::default()
        }));
    }
    let store = started(client).await;
    store.open_interest(InterestSpec {
        interest_id: "hunks".into(),
        collection: Collection::PrHunks,
        target: v1::Target {
            entity_id: Some("file-1".into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 2,
    });
    store.open_interest(InterestSpec {
        interest_id: "markers".into(),
        collection: Collection::Markers,
        target: v1::Target {
            thread_id: Some(THREAD_COORDINATOR.into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 2,
    });
    let s = until(&store, |s| live(s, "hunks") && live(s, "markers")).await;
    let requests: Vec<v1::ListHunksRequest> = state
        .recorded("list_hunks")
        .iter()
        .map(|p| decode(p))
        .collect();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r.file_id == "file-1"));
    assert_eq!(
        page_tokens(&state, "list_markers", |r: v1::ListMarkersRequest| r.window),
        ["", "2"]
    );
    assert_eq!(
        ids(&s.pr_hunks("file-1"), |h| rid_of(&h.r#ref)),
        ["h-1", "h-2", "h-3"],
        "sorted by ordinal then id"
    );
    assert_eq!(
        ids(&s.thread_markers(THREAD_COORDINATOR), |m| rid_of(&m.r#ref)),
        ["m-1", "m-2", "m-3"]
    );
    assert!(s.pr_hunks("file-2").is_empty());
    assert!(s.thread_markers("thread-other").is_empty());
    assert_eq!(s.rejected_malformed_events, 2);

    let mut unlabeled = marker("m-bad", THREAD_COORDINATOR, 1, 1);
    unlabeled.label.clear();
    state.responses.lock().list_markers = Some(Ok(v1::ListMarkersResponse {
        rows: vec![
            marker("m-2", THREAD_COORDINATOR, 1, 2),
            unlabeled,
            marker("m-4", THREAD_COORDINATOR, 3, 1),
        ],
        ..Default::default()
    }));
    let listed = store.markers(THREAD_COORDINATOR).await.unwrap();
    assert_eq!(listed.rows.len(), 2);
    let s = store.snapshot();
    assert_eq!(
        ids(&s.thread_markers(THREAD_COORDINATOR), |m| rid_of(&m.r#ref)),
        ["m-2", "m-4"]
    );
    assert_eq!(s.rejected_malformed_events, 3);
    state.responses.lock().list_markers = Some(Ok(v1::ListMarkersResponse {
        rows: vec![
            marker("m-5", THREAD_COORDINATOR, 0, 1),
            marker("m-6", THREAD_COORDINATOR, 4, 1),
            marker("m-7", THREAD_COORDINATOR, 5, 1),
        ],
        ..Default::default()
    }));
    store.markers_from(THREAD_COORDINATOR, "2").await.unwrap();
    assert_eq!(
        ids(&store.snapshot().thread_markers(THREAD_COORDINATOR), |m| {
            rid_of(&m.r#ref)
        }),
        ["m-2", "m-4", "m-7"]
    );

    state.responses.lock().list_hunks = Some(Ok(v1::ListHunksResponse {
        rows: vec![hunk("h-1", "file-1", 0, 3), hunk("h-4", "file-1", 4, 1)],
        ..Default::default()
    }));
    store.pr_hunks("file-1").await.unwrap();
    assert_eq!(
        ids(&store.snapshot().pr_hunks("file-1"), |h| rid_of(&h.r#ref)),
        ["h-1", "h-4"]
    );
    state.responses.lock().list_hunks = Some(Ok(v1::ListHunksResponse {
        rows: vec![
            hunk("h-5", "file-1", 5, 1),
            hunk("h-6", "file-1", 6, 1),
            hunk("h-7", "file-1", 7, 1),
        ],
        ..Default::default()
    }));
    store.pr_hunks_from("file-1", "2").await.unwrap();
    assert_eq!(store.snapshot().pr_hunks("file-1").len(), 3);

    state.emit(deleted("hunk", "h-1")).await;
    state.emit(deleted("markers", "m-2")).await;
    let s = until(&store, |s| {
        s.pr_hunks("file-1").len() == 2 && s.thread_markers(THREAD_COORDINATOR).len() == 2
    })
    .await;
    assert_eq!(
        ids(&s.pr_hunks("file-1"), |h| rid_of(&h.r#ref)),
        ["h-4", "h-7"]
    );
    assert!(store.pr_hunks("").await.is_err());
    assert!(store.markers_from("", "2").await.is_err());
    store.close();
}
