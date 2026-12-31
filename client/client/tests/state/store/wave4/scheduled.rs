use super::*;

#[tokio::test]
async fn scheduled_tasks_stale_refresh_preserves_live_creates_and_deletions() {
    let (client, state) = mock_with_state();
    let task_a = valid_scheduled_task("task-a", "proj-1", 1);
    let task_b = valid_scheduled_task("task-b", "proj-1", 1);
    let task_c = valid_scheduled_task("task-c", "proj-1", 1);
    let cursor = |c: u64| {
        Some(v1::Cursor {
            environment_id: ENV_LOCAL.into(),
            stream_epoch: "epoch-1".into(),
            cursor: c,
        })
    };

    state.cursor.store(1, Ordering::SeqCst);
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![task_a.clone()],
        page: None,
        at: cursor(1),
    }));

    let store = started(client).await;
    until(&store, |s| s.scheduled_tasks.contains_key("task-a")).await;

    // Start a refresh that captures `[task_a]` at cursor 1, then pause it in flight.
    let release_stale = state.hold_read("list_scheduled_tasks");
    let calls_before = state.call_count("list_scheduled_tasks");
    let stale_refresh = tokio::spawn({
        let store = store.clone();
        async move { store.refresh_scheduled_tasks(Some("proj-1")).await }
    });
    state
        .wait_for_calls("list_scheduled_tasks", calls_before + 1)
        .await;

    // While the refresh is in flight, live stream creates `task-b` (cursor 2) and deletes `task-a` (cursor 3).
    state
        .emit(v1::event::Change::ScheduledTask(task_b.clone()))
        .await;
    until(&store, |s| s.scheduled_tasks.contains_key("task-b")).await;

    state
        .emit(v1::event::Change::Deleted(v1::Ref {
            kind: "scheduled_tasks".into(),
            id: "task-a".into(),
            revision: 2,
            environment_id: ENV_LOCAL.into(),
        }))
        .await;
    until(&store, |s| !s.scheduled_tasks.contains_key("task-a")).await;

    // Release the stale cursor-1 response: it must neither erase `task-b` nor resurrect `task-a`.
    release_stale.send(()).unwrap();
    let stale_listed = stale_refresh.await.unwrap().unwrap();
    assert_eq!(stale_listed.rows.len(), 1);
    let snap = store.snapshot();
    assert!(
        snap.scheduled_tasks.contains_key("task-b"),
        "stale refresh must not erase newly created task-b"
    );
    assert!(
        !snap.scheduled_tasks.contains_key("task-a"),
        "stale refresh must not resurrect deleted task-a"
    );

    // A subsequent refresh at cursor 4 (>= committed cursor 3) installs cleanly.
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![task_b.clone(), task_c.clone()],
        page: None,
        at: cursor(4),
    }));
    let fresh = store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
    assert_eq!(fresh.rows.len(), 2);
    let snap = store.snapshot();
    assert!(snap.scheduled_tasks.contains_key("task-b"));
    assert!(snap.scheduled_tasks.contains_key("task-c"));
    assert!(!snap.scheduled_tasks.contains_key("task-a"));
    store.close();
}

#[tokio::test]
async fn scheduled_tasks_stale_project_refresh_preserves_filtered_live_updates() {
    let (client, state) = mock_with_state();
    let task_old = valid_scheduled_task("task-old", "proj-1", 1);
    let task_new = valid_scheduled_task("task-new", "proj-1", 1);
    let task_fresh = valid_scheduled_task("task-fresh", "proj-1", 1);
    let cursor = |c: u64| {
        Some(v1::Cursor {
            environment_id: ENV_LOCAL.into(),
            stream_epoch: "epoch-1".into(),
            cursor: c,
        })
    };

    state.cursor.store(1, Ordering::SeqCst);
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![task_old.clone()],
        page: None,
        at: cursor(1),
    }));

    // Prefix-filtered project interest does not advance the full-coverage project watermark.
    let store = AkortStore::new(client, scope());
    store.open_interest(InterestSpec {
        interest_id: "sched-filtered".into(),
        collection: Collection::ScheduledTasks,
        target: v1::Target {
            project_id: Some("proj-1".into()),
            ..Default::default()
        },
        filter: "task-".into(),
        page_size: 0,
    });
    store.start();
    until(&store, |s| {
        live(s, "sched-filtered") && s.scheduled_tasks.contains_key("task-old")
    })
    .await;

    // Capture a project-scoped refresh at C0=1 containing `[task-old]` and pause it in flight.
    let release_stale = state.hold_read("list_scheduled_tasks");
    let calls_before = state.call_count("list_scheduled_tasks");
    let stale_refresh = tokio::spawn({
        let store = store.clone();
        async move { store.refresh_scheduled_tasks(Some("proj-1")).await }
    });
    state
        .wait_for_calls("list_scheduled_tasks", calls_before + 1)
        .await;

    // Live create at C1=2 and live delete at C2=3 arrive over the filtered interest.
    state
        .emit_for(
            "sched-filtered",
            v1::event::Change::ScheduledTask(task_new.clone()),
        )
        .await;
    until(&store, |s| s.scheduled_tasks.contains_key("task-new")).await;

    state
        .emit_for(
            "sched-filtered",
            v1::event::Change::Deleted(v1::Ref {
                kind: "scheduled_tasks".into(),
                id: "task-old".into(),
                revision: 2,
                environment_id: ENV_LOCAL.into(),
            }),
        )
        .await;
    until(&store, |s| !s.scheduled_tasks.contains_key("task-old")).await;

    // Delivering the stale C0=1 project refresh must not erase task-new or resurrect task-old.
    release_stale.send(()).unwrap();
    let stale_listed = stale_refresh.await.unwrap().unwrap();
    assert_eq!(stale_listed.rows.len(), 1);
    let snap = store.snapshot();
    assert!(
        snap.scheduled_tasks.contains_key("task-new"),
        "stale project refresh must not erase filtered live create"
    );
    assert!(
        !snap.scheduled_tasks.contains_key("task-old"),
        "stale project refresh must not resurrect filtered live delete"
    );

    // Stale empty project refresh at C0=1 also preserves task-new.
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![],
        page: None,
        at: cursor(1),
    }));
    store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
    assert!(
        store.snapshot().scheduled_tasks.contains_key("task-new"),
        "stale empty project refresh must not erase task-new"
    );

    // Stale global refresh at C0=1 also preserves task-new and does not resurrect task-old.
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![task_old.clone()],
        page: None,
        at: cursor(1),
    }));
    store.refresh_scheduled_tasks(None).await.unwrap();
    let snap = store.snapshot();
    assert!(snap.scheduled_tasks.contains_key("task-new"));
    assert!(!snap.scheduled_tasks.contains_key("task-old"));

    // Fresh project refresh at C3=4 installs cleanly.
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![task_new.clone(), task_fresh.clone()],
        page: None,
        at: cursor(4),
    }));
    store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
    let snap = store.snapshot();
    assert!(snap.scheduled_tasks.contains_key("task-new"));
    assert!(snap.scheduled_tasks.contains_key("task-fresh"));
    assert!(!snap.scheduled_tasks.contains_key("task-old"));
    store.close();
}

#[tokio::test]
async fn scheduled_tasks_filtered_replay_gap_prunes_deleted_and_preserves_outside_and_newer() {
    let (client, state) = mock_with_state();
    let task_gap_del = valid_scheduled_task("task-gap-del", "proj-1", 1);
    let other_keep = valid_scheduled_task("other-keep", "proj-1", 1);
    let task_newer = valid_scheduled_task("task-newer", "proj-1", 1);
    let other_at_4 = valid_scheduled_task("other-at-4", "proj-1", 1);
    let cursor = |c: u64| {
        Some(v1::Cursor {
            environment_id: ENV_LOCAL.into(),
            stream_epoch: "epoch-1".into(),
            cursor: c,
        })
    };

    state.cursor.store(1, Ordering::SeqCst);
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![task_gap_del.clone()],
        page: None,
        at: cursor(1),
    }));

    let store = AkortStore::new(client, scope());
    store.open_interest(InterestSpec {
        interest_id: "sched-filtered".into(),
        collection: Collection::ScheduledTasks,
        target: v1::Target {
            project_id: Some("proj-1".into()),
            ..Default::default()
        },
        filter: "task-".into(),
        page_size: 0,
    });
    store.start();
    until(&store, |s| {
        live(s, "sched-filtered") && s.scheduled_tasks.contains_key("task-gap-del")
    })
    .await;

    // Seed a sibling task outside the `"task-"` prefix via a separate non-covering interest.
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![other_keep.clone()],
        page: None,
        at: cursor(1),
    }));
    store.open_interest(InterestSpec {
        interest_id: "sched-other".into(),
        collection: Collection::ScheduledTasks,
        target: v1::Target {
            project_id: Some("proj-1".into()),
            ..Default::default()
        },
        filter: "other-".into(),
        page_size: 0,
    });
    until(&store, |s| {
        live(s, "sched-other") && s.scheduled_tasks.contains_key("other-keep")
    })
    .await;

    // Simulate replay gap on `sched-filtered` where `task-gap-del` was deleted before C_gap=5.
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![],
        page: None,
        at: cursor(5),
    }));
    let release_gap_snap = state.hold_read("list_scheduled_tasks");
    let calls_before = state.call_count("list_scheduled_tasks");
    let subs_before = state.subscribes.lock().len();
    let gen_before = store
        .snapshot()
        .interest("sched-filtered")
        .expect("sched-filtered status")
        .generation;

    let tx = state.events.lock().clone().expect("sync stream open");
    tx.send(Ok(v1::ServerFrame {
        frame: Some(v1::server_frame::Frame::Gap(v1::GapFrame {
            interest_id: "sched-filtered".into(),
            generation: gen_before,
            from_cursor: 1,
            to_cursor: 5,
            reason: "replay_gap".into(),
        })),
    }))
    .await
    .expect("deliver gap");

    state.wait_for_subscribes(subs_before + 1).await;
    state
        .wait_for_calls("list_scheduled_tasks", calls_before + 1)
        .await;

    // While the replacement snapshot at C_gap=5 is in flight, a newer live delta arrives at
    // C_newer=6 on the matching `sched-filtered` interest (buffered until snapshot install).
    state.cursor.store(5, Ordering::SeqCst);
    state
        .emit_for(
            "sched-filtered",
            v1::event::Change::ScheduledTask(task_newer.clone()),
        )
        .await;

    // Release the replacement snapshot at C_gap=5 and wait for `sched-filtered` to return to Live.
    release_gap_snap.send(()).unwrap();
    until(&store, move |s| {
        s.interest("sched-filtered").is_some_and(|i| {
            i.generation > gen_before
                && i.phase == InterestPhase::Live
                && i.applied_cursor.is_some()
        }) && s.scheduled_tasks.contains_key("task-newer")
    })
    .await;

    let snap = store.snapshot();
    assert!(
        !snap.scheduled_tasks.contains_key("task-gap-del"),
        "task-gap-del inside (proj-1, \"task-\") must be pruned across replay gap"
    );
    assert!(
        snap.scheduled_tasks.contains_key("other-keep"),
        "other-keep outside \"task-\" prefix filter must not be pruned"
    );
    assert!(
        snap.scheduled_tasks.contains_key("task-newer"),
        "task-newer with live upsert at C_newer=6 > C_gap=5 must be preserved"
    );

    // A delayed project refresh at cursor 4 must NOT resurrect `task-gap-del` or any unseen
    // `task-` row covered by the complete prefix snapshot at cursor 5, while unrelated rows
    // (`other-at-4`) outside `"task-"` still merge cleanly.
    let task_unseen_at_4 = valid_scheduled_task("task-unseen-at-4", "proj-1", 1);
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![
            other_keep.clone(),
            other_at_4.clone(),
            task_gap_del.clone(),
            task_unseen_at_4.clone(),
        ],
        page: None,
        at: cursor(4),
    }));
    store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
    let snap = store.snapshot();
    assert!(
        snap.scheduled_tasks.contains_key("other-at-4"),
        "covering refresh at cursor 4 must not be rejected by prefix-only snapshot at cursor 5"
    );
    assert!(snap.scheduled_tasks.contains_key("other-keep"));
    assert!(snap.scheduled_tasks.contains_key("task-newer"));
    assert!(
        !snap.scheduled_tasks.contains_key("task-gap-del"),
        "delayed project refresh at cursor 4 must not resurrect task pruned at cursor 5"
    );
    assert!(
        !snap.scheduled_tasks.contains_key("task-unseen-at-4"),
        "delayed project refresh at cursor 4 must not resurrect unseen task inside newer prefix filter"
    );
    store.close();
}

#[tokio::test]
async fn project_scoped_all_snapshot_populates_scheduled_tasks_and_advances_watermark() {
    let (client, state) = mock_with_state();
    let task_p1 = valid_scheduled_task("task-p1", "proj-1", 1);
    let task_p2 = valid_scheduled_task("task-p2", "proj-2", 1);
    let task_p2_extra = valid_scheduled_task("task-p2-extra", "proj-2", 1);
    let task_stale = valid_scheduled_task("task-stale", "proj-1", 1);
    let task_fresh = valid_scheduled_task("task-fresh", "proj-1", 1);
    let cursor = |c: u64| {
        Some(v1::Cursor {
            environment_id: ENV_LOCAL.into(),
            stream_epoch: "epoch-1".into(),
            cursor: c,
        })
    };

    let store = AkortStore::new(client, scope());
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![task_p2.clone()],
        page: None,
        at: cursor(1),
    }));
    store.refresh_scheduled_tasks(Some("proj-2")).await.unwrap();

    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![task_p1.clone(), task_p2_extra.clone()],
        page: None,
        at: cursor(5),
    }));
    let calls_before = state.call_count("list_scheduled_tasks");
    store.open_interest(InterestSpec {
        interest_id: "all-proj-1".into(),
        collection: Collection::All,
        target: v1::Target {
            project_id: Some("proj-1".into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 0,
    });
    store.start();
    until(&store, |s| {
        live(s, "all-proj-1") && s.scheduled_tasks.contains_key("task-p1")
    })
    .await;

    assert_eq!(state.call_count("list_scheduled_tasks"), calls_before + 1);
    let req: v1::ListScheduledTasksRequest = last_decoded(&state, "list_scheduled_tasks");
    assert_eq!(req.project_id.as_deref(), Some("proj-1"));
    assert_eq!(req.scheduled_task_id, None);
    assert_eq!(req.enabled_only, None);
    assert_eq!(
        req.window.unwrap().target.unwrap().project_id.as_deref(),
        Some("proj-1")
    );

    let snap = store.snapshot();
    assert!(
        snap.scheduled_tasks.contains_key("task-p1"),
        "project-scoped All initial snapshot must populate existing proj-1 tasks"
    );
    assert!(
        snap.scheduled_tasks.contains_key("task-p2"),
        "project-scoped All initial snapshot must not prune proj-2 tasks"
    );
    assert!(
        !snap.scheduled_tasks.contains_key("task-p2-extra"),
        "project-scoped All initial snapshot must exclude other projects' tasks"
    );

    store.close_interest("all-proj-1");
    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![task_stale.clone()],
        page: None,
        at: cursor(4),
    }));
    store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
    let snap = store.snapshot();
    assert!(snap.scheduled_tasks.contains_key("task-p1"));
    assert!(
        !snap.scheduled_tasks.contains_key("task-stale"),
        "stale proj-1 refresh at cursor 4 must be rejected by watermark advanced at cursor 5"
    );

    state.responses.lock().list_scheduled_tasks = Some(Ok(v1::ListScheduledTasksResponse {
        rows: vec![task_p1.clone(), task_fresh.clone()],
        page: None,
        at: cursor(6),
    }));
    store.refresh_scheduled_tasks(Some("proj-1")).await.unwrap();
    let snap = store.snapshot();
    assert!(snap.scheduled_tasks.contains_key("task-p1"));
    assert!(snap.scheduled_tasks.contains_key("task-fresh"));
    assert!(snap.scheduled_tasks.contains_key("task-p2"));
    assert!(!snap.scheduled_tasks.contains_key("task-stale"));
    store.close();
}

#[tokio::test]
async fn scheduled_tasks_row_budget_wire_validation_and_live_upsert_cap() {
    // P1 #7: a valid maximum-size task passes admission; an oversized task is rejected.
    let mut snap = StoreSnapshot::default();
    let max_valid = v1::ScheduledTask {
        id: "sched-max-valid-0001".into(),
        project_id: "proj-max-valid-0001".into(),
        bound_mission_id: Some("mission-max-valid-0001".into()),
        title: "t".repeat(akort_proto::MAX_SCHEDULE_TITLE_BYTES),
        prompt: "p".repeat(akort_proto::MAX_SCHEDULE_PROMPT_BYTES),
        trigger: Some(v1::ScheduledTaskTrigger {
            kind: Some(v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
                expression: "0 9 * * 1-5".into(),
                timezone: "z".repeat(akort_proto::MAX_SCHEDULE_TIMEZONE_BYTES),
            })),
        }),
        enabled: true,
        last_run_status: Some(v1::ScheduledTaskRunStatus::Failed as i32),
        last_run_mission_id: Some("mission-last-run-0001".into()),
        last_error: Some("e".repeat(akort_proto::MAX_SCHEDULE_ERROR_BYTES)),
        client_request_id: "0195f2c0-0000-7000-8000-000000000001".into(),
        revision: 1,
        ..Default::default()
    };
    snap.apply_change(v1::event::Change::ScheduledTask(max_valid.clone()));
    assert_eq!(snap.rejected_malformed_events, 0);
    assert!(snap.scheduled_tasks.contains_key(&max_valid.id));

    let mut oversized = max_valid.clone();
    oversized.id = "sched-oversized".into();
    oversized.prompt = "p".repeat(akort_proto::MAX_SCHEDULE_TASK_RECORD_BYTES + 1);
    snap.apply_change(v1::event::Change::ScheduledTask(oversized));
    assert_eq!(snap.rejected_malformed_events, 1);
    assert!(!snap.scheduled_tasks.contains_key("sched-oversized"));

    // P2 F1009: reject missing trigger, missing trigger kind, unknown run status, and >7 weekdays.
    let mut no_trigger = valid_scheduled_task("sched-no-trigger", "proj-1", 1);
    no_trigger.trigger = None;
    snap.apply_change(v1::event::Change::ScheduledTask(no_trigger));
    assert_eq!(snap.rejected_malformed_events, 2);
    assert!(!snap.scheduled_tasks.contains_key("sched-no-trigger"));

    let mut empty_trigger = valid_scheduled_task("sched-empty-trigger", "proj-1", 1);
    empty_trigger.trigger = Some(v1::ScheduledTaskTrigger { kind: None });
    snap.apply_change(v1::event::Change::ScheduledTask(empty_trigger));
    assert_eq!(snap.rejected_malformed_events, 3);
    assert!(!snap.scheduled_tasks.contains_key("sched-empty-trigger"));

    let mut bad_status = valid_scheduled_task("sched-bad-status", "proj-1", 1);
    bad_status.last_run_status = Some(99);
    snap.apply_change(v1::event::Change::ScheduledTask(bad_status));
    assert_eq!(snap.rejected_malformed_events, 4);
    assert!(!snap.scheduled_tasks.contains_key("sched-bad-status"));

    let mut missing_status = valid_scheduled_task("sched-missing-status", "proj-1", 1);
    missing_status.last_run_status = None;
    snap.apply_change(v1::event::Change::ScheduledTask(missing_status));
    assert_eq!(snap.rejected_malformed_events, 5);
    assert!(!snap.scheduled_tasks.contains_key("sched-missing-status"));

    let mut too_many_weekdays = valid_scheduled_task("sched-bad-weekdays", "proj-1", 1);
    too_many_weekdays.trigger = Some(v1::ScheduledTaskTrigger {
        kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
            v1::FixedTimeTrigger {
                time_of_day: "09:00".into(),
                weekdays: vec![0, 1, 2, 3, 4, 5, 6, 7],
                timezone: "UTC".into(),
            },
        )),
    });
    snap.apply_change(v1::event::Change::ScheduledTask(too_many_weekdays));
    assert_eq!(snap.rejected_malformed_events, 6);
    assert!(!snap.scheduled_tasks.contains_key("sched-bad-weekdays"));

    // P2 F1014: live upserts enforce the 1,024-row cap.
    const MAX_ROWS: usize = 1024;
    let mut capped = StoreSnapshot::default();
    for i in 0..=MAX_ROWS {
        let task = valid_scheduled_task(&format!("sched-{i:04}"), "proj-1", 1);
        capped.apply_change(v1::event::Change::ScheduledTask(task));
    }
    assert_eq!(capped.rejected_malformed_events, 0);
    assert_eq!(capped.scheduled_tasks.len(), MAX_ROWS);
    assert!(!capped.scheduled_tasks.contains_key("sched-0000"));
    assert!(
        capped
            .scheduled_tasks
            .contains_key(&format!("sched-{MAX_ROWS:04}"))
    );
}
