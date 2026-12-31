use super::*;

#[tokio::test]
async fn scheduled_tasks_round_trip_and_stream_against_shadow() {
    let (client, _controls, store) = started().await;
    assert!(store.snapshot().scheduled_tasks.is_empty());

    let err = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            title: Some("Too fast".into()),
            prompt: Some("ping".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                    v1::IntervalTrigger { every_ms: 59_999 },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(err, akort_client::ClientError::InvalidArgument(_)));

    let err = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            title: Some("   ".into()),
            prompt: Some("ping".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                    v1::IntervalTrigger { every_ms: 60_000 },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(err, akort_client::ClientError::InvalidArgument(_)));

    let created = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Nightly audit".into()),
            prompt: Some("Run the nightly audit.".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                    v1::IntervalTrigger { every_ms: 120_000 },
                )),
            }),
            enabled: Some(true),
            fresh_session: Some(true),
            max_iterations: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&created), v1::ReceiptPhase::Completed);
    let task_id = created.result.unwrap().id;
    let tid = task_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&tid)).await;
    let task = &s.scheduled_tasks[&task_id];
    assert_eq!(task.title, "Nightly audit");
    assert_eq!(task.project_id, "proj-1");
    assert!(task.enabled);
    assert!(task.fresh_session);
    assert!(task.next_run_at_ms.is_some());
    assert_eq!(task.max_iterations, Some(2));
    assert_eq!(task.run_count, 0);
    assert_eq!(task.revision, 1);

    let listed = store
        .list_scheduled_tasks(v1::ListScheduledTasksRequest {
            project_id: Some("proj-1".into()),
            enabled_only: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(listed.rows.len(), 1);
    assert_eq!(listed.rows[0].id, task_id);

    let other_project = store
        .list_scheduled_tasks(v1::ListScheduledTasksRequest {
            project_id: Some("proj-other".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(other_project.rows.is_empty());

    let paused = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(task_id.clone()),
            enabled: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&paused), v1::ReceiptPhase::Completed);
    let tid = task_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks
            .get(&tid)
            .is_some_and(|t| !t.enabled && t.revision == 2)
    })
    .await;
    assert!(s.scheduled_tasks[&task_id].next_run_at_ms.is_none());

    let disabled_list = store
        .list_scheduled_tasks(v1::ListScheduledTasksRequest {
            enabled_only: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(disabled_list.rows.is_empty());

    let resumed = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(task_id.clone()),
            enabled: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&resumed), v1::ReceiptPhase::Completed);
    let tid = task_id.clone();
    until(&store, move |s| {
        s.scheduled_tasks
            .get(&tid)
            .is_some_and(|t| t.enabled && t.next_run_at_ms.is_some() && t.revision == 3)
    })
    .await;

    let run1 = store.run_scheduled_task_now(&task_id).await.unwrap();
    assert_eq!(phase(&run1), v1::ReceiptPhase::Completed);
    let tid = task_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks
            .get(&tid)
            .is_some_and(|t| t.run_count == 1)
    })
    .await;
    let task = &s.scheduled_tasks[&task_id];
    assert_eq!(
        task.last_run_status,
        Some(v1::ScheduledTaskRunStatus::Succeeded as i32)
    );
    assert!(task.enabled);
    assert!(task.last_run_at_ms.is_some());

    let run2 = store.run_scheduled_task_now(&task_id).await.unwrap();
    assert_eq!(phase(&run2), v1::ReceiptPhase::Completed);
    let tid = task_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks
            .get(&tid)
            .is_some_and(|t| t.run_count == 2 && !t.enabled)
    })
    .await;
    assert!(s.scheduled_tasks[&task_id].next_run_at_ms.is_none());

    let once_receipt = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("One-shot".into()),
            prompt: Some("Once only.".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
                    run_at_ms: 9_999_999_999_000,
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    let once_id = once_receipt.result.unwrap().id;
    let oid = once_id.clone();
    until(&store, move |s| s.scheduled_tasks.contains_key(&oid)).await;
    let once_run = store.run_scheduled_task_now(&once_id).await.unwrap();
    assert_eq!(phase(&once_run), v1::ReceiptPhase::Completed);
    let oid = once_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks
            .get(&oid)
            .is_some_and(|t| !t.enabled && t.run_count == 1 && t.next_run_at_ms.is_none())
    })
    .await;
    assert_eq!(s.scheduled_tasks.len(), 2);

    let observer = AkortStore::new(client.clone(), scope());
    observer.open_environment_interest();
    observer.start();
    let tid = task_id.clone();
    let oid = once_id.clone();
    until(&observer, move |s| {
        live(s, "environment")
            && s.scheduled_tasks.contains_key(&tid)
            && s.scheduled_tasks.contains_key(&oid)
    })
    .await;
    let refreshed = observer
        .refresh_scheduled_tasks(Some("proj-1"))
        .await
        .unwrap();
    assert_eq!(refreshed.rows.len(), 2);
    assert!(refreshed.complete);
    observer.close();

    let deleted = store.delete_scheduled_task(&task_id).await.unwrap();
    assert_eq!(phase(&deleted), v1::ReceiptPhase::Completed);
    let tid = task_id.clone();
    until(&store, move |s| !s.scheduled_tasks.contains_key(&tid)).await;
    store.close();
}

#[tokio::test]
async fn scheduled_tasks_project_filtered_subscription_isolates_live_and_replay() {
    let (client, controls, writer) = started().await;

    let sub_a = AkortStore::new(client.clone(), scope());
    sub_a.open_interest(InterestSpec {
        interest_id: "sched-proj-a".into(),
        collection: Collection::ScheduledTasks,
        target: v1::Target {
            project_id: Some("proj-a".into()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 0,
    });
    sub_a.start();
    until(&sub_a, |s| live(s, "sched-proj-a")).await;

    let make_req = |project_id: &str, title: &str| v1::UpsertScheduledTaskRequest {
        project_id: Some(project_id.into()),
        title: Some(title.into()),
        prompt: Some(format!("Run {title}")),
        trigger: Some(v1::ScheduledTaskTrigger {
            kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                v1::IntervalTrigger { every_ms: 60_000 },
            )),
        }),
        ..Default::default()
    };

    // Create task in proj-b, then task in proj-a: live stream must deliver only proj-a to sub_a.
    let b1_id = writer
        .upsert_scheduled_task(make_req("proj-b", "B1"))
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let a1_id = writer
        .upsert_scheduled_task(make_req("proj-a", "A1"))
        .await
        .unwrap()
        .result
        .unwrap()
        .id;

    let a1_check = a1_id.clone();
    let s = until(&sub_a, move |s| s.scheduled_tasks.contains_key(&a1_check)).await;
    assert!(s.scheduled_tasks.contains_key(&a1_id));
    assert!(
        !s.scheduled_tasks.contains_key(&b1_id),
        "proj-a subscriber must not receive live proj-b upsert"
    );

    // Delete proj-b task and update proj-a task: sub_a stays isolated on live stream.
    let del_b = writer.delete_scheduled_task(&b1_id).await.unwrap();
    assert_eq!(phase(&del_b), v1::ReceiptPhase::Completed);
    let upd_a = writer
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(a1_id.clone()),
            title: Some("A1 updated".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&upd_a), v1::ReceiptPhase::Completed);
    let a1_check = a1_id.clone();
    let s = until(&sub_a, move |s| {
        s.scheduled_tasks
            .get(&a1_check)
            .is_some_and(|t| t.title == "A1 updated")
    })
    .await;
    assert!(!s.scheduled_tasks.contains_key(&b1_id));

    // Also verify replay path on ShadowBackend (after_cursor = Some(0)) isolates proj-b creates & deletes.
    let b2_id = writer
        .upsert_scheduled_task(make_req("proj-b", "B2"))
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let cursor_before_replay = controls.head().cursor;
    let b3_id = writer
        .upsert_scheduled_task(make_req("proj-b", "B3"))
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let _ = writer.delete_scheduled_task(&b3_id).await.unwrap();
    let a2_id = writer
        .upsert_scheduled_task(make_req("proj-a", "A2"))
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let _ = writer.delete_scheduled_task(&a1_id).await.unwrap();

    use tokio_stream::StreamExt;
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let mut inbound = client
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap();
    tx.send(v1::ClientFrame {
        frame: Some(v1::client_frame::Frame::Subscribe(v1::SubscribeRequest {
            interest_id: "replay-proj-a".into(),
            generation: 1,
            target: Some(v1::Target {
                environment_id: ENV_LOCAL.into(),
                project_id: Some("proj-a".into()),
                ..Default::default()
            }),
            collection: Collection::ScheduledTasks.wire().into(),
            after_cursor: Some(cursor_before_replay),
            stream_epoch: Some(controls.head().stream_epoch),
            ..Default::default()
        })),
    })
    .await
    .unwrap();

    let mut replayed_upserts = Vec::new();
    let mut replayed_deletes = Vec::new();
    while let Some(frame) = within(inbound.next()).await {
        let frame = frame.unwrap();
        match frame.frame {
            Some(v1::server_frame::Frame::Delta(delta)) => match delta.event.and_then(|e| e.change)
            {
                Some(v1::event::Change::ScheduledTask(t)) => replayed_upserts.push(t.id),
                Some(v1::event::Change::Deleted(r)) => {
                    assert_eq!(r.kind, "scheduled_tasks");
                    replayed_deletes.push(r.id);
                }
                _ => {}
            },
            Some(v1::server_frame::Frame::CaughtUp(_)) => break,
            _ => {}
        }
    }
    assert_eq!(replayed_upserts, vec![a2_id]);
    assert_eq!(replayed_deletes, vec![a1_id]);
    assert!(!replayed_upserts.contains(&b2_id));
    assert!(!replayed_upserts.contains(&b3_id));
    assert!(!replayed_deletes.contains(&b3_id));

    sub_a.close();
    writer.close();
}

#[tokio::test]
async fn scheduled_tasks_shadow_parity_not_found_exhausted_once_and_next_run_preservation() {
    let (_client, controls, store) = started().await;
    let now_ms = controls.now().timestamp_millis();

    // 1. Upsert with unknown non-empty ID must return NotFound (never silently create).
    let missing = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some("sched-does-not-exist".into()),
            project_id: Some("proj-1".into()),
            title: Some("Ghost".into()),
            prompt: Some("Should not exist".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                    v1::IntervalTrigger { every_ms: 60_000 },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&missing), v1::ReceiptPhase::Rejected);
    assert_eq!(
        missing.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::NotFound as i32)
    );
    assert!(
        !store
            .snapshot()
            .scheduled_tasks
            .contains_key("sched-does-not-exist")
    );

    // 2. Past Once timestamp rejected on create even when enabled=false.
    let past_once = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Past once".into()),
            prompt: Some("Too late".into()),
            enabled: Some(false),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
                    run_at_ms: now_ms - 1_000,
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&past_once), v1::ReceiptPhase::Rejected);
    assert_eq!(
        past_once.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );

    // 3. Enabled recurring task: run_scheduled_task_now preserves future next_run_at_ms, and rejects once exhausted.
    let recurring_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Recurring".into()),
            prompt: Some("Ping".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                    v1::IntervalTrigger { every_ms: 600_000 },
                )),
            }),
            enabled: Some(true),
            max_iterations: Some(2),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let rid = recurring_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&rid)).await;
    let original_next = s.scheduled_tasks[&recurring_id].next_run_at_ms.unwrap();
    assert!(original_next > now_ms);

    // Advance clock slightly (still before original_next), then run_now: original_next must be preserved!
    inject(&controls, ScenarioInput::AdvanceClock { seconds: 30 }).await;
    let run1 = store.run_scheduled_task_now(&recurring_id).await.unwrap();
    assert_eq!(phase(&run1), v1::ReceiptPhase::Completed);
    let rid = recurring_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks
            .get(&rid)
            .is_some_and(|t| t.run_count == 1)
    })
    .await;
    assert_eq!(
        s.scheduled_tasks[&recurring_id].next_run_at_ms,
        Some(original_next),
        "manual run_now must preserve existing future next_run_at_ms"
    );

    // Second run exhausts max_iterations=2.
    let run2 = store.run_scheduled_task_now(&recurring_id).await.unwrap();
    assert_eq!(phase(&run2), v1::ReceiptPhase::Completed);
    let rid = recurring_id.clone();
    until(&store, move |s| {
        s.scheduled_tasks
            .get(&rid)
            .is_some_and(|t| t.run_count == 2 && !t.enabled)
    })
    .await;

    // Third run_now on exhausted max_iterations task must be rejected.
    let run3 = store.run_scheduled_task_now(&recurring_id).await.unwrap();
    assert_eq!(phase(&run3), v1::ReceiptPhase::Rejected);
    assert_eq!(
        run3.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );

    // Re-enabling without raising max_iterations must be rejected.
    let bad_reenable = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(recurring_id.clone()),
            enabled: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&bad_reenable), v1::ReceiptPhase::Rejected);

    // Raising max_iterations allows re-enabling.
    let good_reenable = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(recurring_id.clone()),
            enabled: Some(true),
            max_iterations: Some(3),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&good_reenable), v1::ReceiptPhase::Completed);

    // 4. Exhausted Once task rejects second run_now and re-enable without a replacement trigger.
    let future_ms = controls.now().timestamp_millis() + 3_600_000;
    let once_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("One-shot".into()),
            prompt: Some("Once".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
                    run_at_ms: future_ms,
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let oid = once_id.clone();
    until(&store, move |s| s.scheduled_tasks.contains_key(&oid)).await;

    let once_run1 = store.run_scheduled_task_now(&once_id).await.unwrap();
    assert_eq!(phase(&once_run1), v1::ReceiptPhase::Completed);
    let oid = once_id.clone();
    until(&store, move |s| {
        s.scheduled_tasks
            .get(&oid)
            .is_some_and(|t| t.run_count == 1 && !t.enabled)
    })
    .await;

    let once_run2 = store.run_scheduled_task_now(&once_id).await.unwrap();
    assert_eq!(phase(&once_run2), v1::ReceiptPhase::Rejected);
    assert_eq!(
        once_run2.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );

    let once_bad_reenable = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(once_id.clone()),
            enabled: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&once_bad_reenable), v1::ReceiptPhase::Rejected);

    let once_past_rearm = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(once_id.clone()),
            enabled: Some(true),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
                    run_at_ms: controls.now().timestamp_millis() - 1_000,
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&once_past_rearm), v1::ReceiptPhase::Rejected);

    let rearmed_run_at = future_ms + 3_600_000;
    let once_good_reenable = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(once_id.clone()),
            enabled: Some(true),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
                    run_at_ms: rearmed_run_at,
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&once_good_reenable), v1::ReceiptPhase::Completed);
    let oid = once_id.clone();
    let s = until(&store, move |s| {
        s.scheduled_tasks.get(&oid).is_some_and(|t| {
            t.enabled && t.run_count == 0 && t.next_run_at_ms == Some(rearmed_run_at)
        })
    })
    .await;
    assert_eq!(s.scheduled_tasks[&once_id].run_count, 0);
    assert_eq!(
        s.scheduled_tasks[&once_id].next_run_at_ms,
        Some(rearmed_run_at)
    );

    // Rearmed Once task can be executed again and then returns to exhausted state.
    let once_rearmed_run = store.run_scheduled_task_now(&once_id).await.unwrap();
    assert_eq!(phase(&once_rearmed_run), v1::ReceiptPhase::Completed);
    let oid = once_id.clone();
    until(&store, move |s| {
        s.scheduled_tasks
            .get(&oid)
            .is_some_and(|t| t.run_count == 1 && !t.enabled && t.next_run_at_ms.is_none())
    })
    .await;

    // 5. FixedTime and Cron triggers compute real strictly-future UTC deadlines (not flat +1h).
    use chrono::{DateTime, Datelike, Timelike, Utc};
    let check_now_ms = controls.now().timestamp_millis();
    let fixed_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Fixed UTC".into()),
            prompt: Some("Daily standup".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
                    v1::FixedTimeTrigger {
                        time_of_day: "09:30".into(),
                        weekdays: vec![5, 1, 3, 1],
                        timezone: "UTC".into(),
                    },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let fid = fixed_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&fid)).await;
    let fixed_task = &s.scheduled_tasks[&fixed_id];
    let fixed_next_ms = fixed_task
        .next_run_at_ms
        .expect("fixed_time next_run_at_ms");
    assert!(fixed_next_ms > check_now_ms);
    let fixed_dt = DateTime::<Utc>::from_timestamp_millis(fixed_next_ms).unwrap();
    assert_eq!(
        (fixed_dt.hour(), fixed_dt.minute(), fixed_dt.second()),
        (9, 30, 0)
    );
    assert!(matches!(
        fixed_dt.weekday().num_days_from_sunday(),
        1 | 3 | 5
    ));
    assert_eq!(
        fixed_task
            .trigger
            .as_ref()
            .and_then(|t| match t.kind.as_ref() {
                Some(v1::scheduled_task_trigger::Kind::FixedTime(ft)) =>
                    Some(ft.weekdays.as_slice()),
                _ => None,
            }),
        Some(&[1, 3, 5][..])
    );

    let bad_fixed = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Bad Fixed".into()),
            prompt: Some("Invalid time".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
                    v1::FixedTimeTrigger {
                        time_of_day: "25:99".into(),
                        weekdays: vec![1],
                        timezone: "UTC".into(),
                    },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&bad_fixed), v1::ReceiptPhase::Rejected);

    let cron_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Cron UTC".into()),
            prompt: Some("Weekday afternoon".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
                    expression: "15 14 * * 1-5".into(),
                    timezone: "UTC".into(),
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let cid = cron_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&cid)).await;
    let cron_next_ms = s.scheduled_tasks[&cron_id]
        .next_run_at_ms
        .expect("cron next_run_at_ms");
    assert!(cron_next_ms > check_now_ms);
    let cron_dt = DateTime::<Utc>::from_timestamp_millis(cron_next_ms).unwrap();
    assert_eq!(
        (cron_dt.hour(), cron_dt.minute(), cron_dt.second()),
        (14, 15, 0)
    );
    assert!((1..=5).contains(&cron_dt.weekday().num_days_from_sunday()));

    let unreachable_cron = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Feb 31".into()),
            prompt: Some("Never".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
                    expression: "0 0 31 2 *".into(),
                    timezone: "UTC".into(),
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&unreachable_cron), v1::ReceiptPhase::Rejected);

    store.close();
}

#[tokio::test]
async fn scheduled_tasks_shadow_iana_timezone_parity() {
    use akort_client::ScenarioInput;
    use chrono::{TimeZone, Utc};

    let (_client, controls, store) = started().await;
    // Advance virtual clock to June (EDT = UTC-4) before 09:30 America/New_York (13:30Z).
    let june_base = Utc
        .with_ymd_and_hms(2027, 6, 15, 10, 0, 0)
        .single()
        .unwrap();
    let delta_secs = june_base
        .signed_duration_since(controls.now())
        .num_seconds();
    controls
        .inject(ScenarioInput::AdvanceClock {
            seconds: delta_secs,
        })
        .await
        .unwrap();
    let expected_ms = Utc
        .with_ymd_and_hms(2027, 6, 15, 13, 30, 0)
        .single()
        .unwrap()
        .timestamp_millis();

    let fixed_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Fixed NY June".into()),
            prompt: Some("Morning check".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
                    v1::FixedTimeTrigger {
                        time_of_day: "09:30".into(),
                        weekdays: vec![],
                        timezone: "America/New_York".into(),
                    },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let fid = fixed_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&fid)).await;
    assert_eq!(
        s.scheduled_tasks[&fixed_id].next_run_at_ms,
        Some(expected_ms)
    );

    let cron_id = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Cron NY June".into()),
            prompt: Some("Morning cron".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
                    expression: "30 9 * * *".into(),
                    timezone: "America/New_York".into(),
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap()
        .result
        .unwrap()
        .id;
    let cid = cron_id.clone();
    let s = until(&store, move |s| s.scheduled_tasks.contains_key(&cid)).await;
    assert_eq!(
        s.scheduled_tasks[&cron_id].next_run_at_ms,
        Some(expected_ms)
    );

    let bad_fixed_tz = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Bad Fixed TZ".into()),
            prompt: Some("Invalid timezone".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
                    v1::FixedTimeTrigger {
                        time_of_day: "09:30".into(),
                        weekdays: vec![],
                        timezone: "Mars/Olympus".into(),
                    },
                )),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&bad_fixed_tz), v1::ReceiptPhase::Rejected);

    let bad_cron_tz = store
        .upsert_scheduled_task(v1::UpsertScheduledTaskRequest {
            project_id: Some("proj-1".into()),
            title: Some("Bad Cron TZ".into()),
            prompt: Some("Invalid timezone".into()),
            trigger: Some(v1::ScheduledTaskTrigger {
                kind: Some(v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
                    expression: "30 9 * * *".into(),
                    timezone: "Mars/Olympus".into(),
                })),
            }),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(phase(&bad_cron_tz), v1::ReceiptPhase::Rejected);

    store.close();
}
