use std::sync::Arc;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::import_scope::{ImportOrigin, encode_import_origin, import_origin_key};
use akort_daemon_kernel::storage::{OpenOptions, Store, set_meta};
use akort_daemon_kernel::test_support::TempDir;
use tokio::sync::Notify;

use super::*;

#[test]
fn retry_backoff_is_exponential_and_capped() {
    assert_eq!(retry_backoff(1), Duration::from_secs(1));
    assert_eq!(retry_backoff(2), Duration::from_secs(2));
    assert_eq!(retry_backoff(3), Duration::from_secs(4));
    assert_eq!(retry_backoff(4), Duration::from_secs(8));
    assert_eq!(retry_backoff(5), Duration::from_secs(16));
    assert_eq!(retry_backoff(6), Duration::from_secs(30));
    assert_eq!(retry_backoff(20), Duration::from_secs(30));
}

fn open_store(dir: &TempDir) -> Store {
    let options = OpenOptions {
        state_dir: &dir.0,
        environment_id: Some("env"),
        clock: Arc::new(SystemClock),
        outbox_notify: Arc::new(Notify::new()),
        mesh: Default::default(),
    };
    Store::open(options, |_| Ok(())).expect("open store")
}

/// The newest run's subject carries the revision its dispatch saved.
fn assert_subject_names_revision(store: &Store, task_id: &str) {
    let rows = activity_rows(store);
    let subject = rows.last().and_then(|row| row.subject.as_ref());
    let state = store.state.read();
    let task = state.get::<v1::ScheduledTask>(task_id).expect("task");
    let expected = format!("{task_id}#{}", task.revision);
    assert_eq!(subject.map(|r| r.id.as_str()), Some(expected.as_str()));
}

fn activity_rows(store: &Store) -> Vec<v1::ActivityEvent> {
    store
        .state
        .read()
        .tables
        .activity
        .values()
        .cloned()
        .collect()
}

fn interval_trigger() -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(v1::scheduled_task_trigger::Kind::Interval(
            v1::IntervalTrigger {
                every_ms: 3_600_000,
            },
        )),
    }
}

fn once_trigger(run_at_ms: i64) -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
            run_at_ms,
        })),
    }
}

fn pin_agent(tx: &mut Tx<'_>, agent_id: &str) {
    tx.put(v1::Pin {
        r#ref: Some(tx.make_ref("pins", agent_id, 1)),
        agent_id: agent_id.to_owned(),
        generation: 1,
        route: Some(v1::RouteTarget {
            harness_key: "codex".to_owned(),
            model_key: "gpt-5".to_owned(),
            ..Default::default()
        }),
        account_key: "acct-1".to_owned(),
        ..Default::default()
    });
}

#[tokio::test]
async fn dispatches_record_started_and_failed_activity_rows() {
    let dir = TempDir::new("sched-activity");
    let store = open_store(&dir);

    let (project_id, mission_id, ok_task_id, fail_task_id) = store
        .run(|writer| {
            writer.internal(|tx| {
                let project_id = "proj-sched".to_owned();
                tx.put(v1::Project {
                    r#ref: Some(tx.make_ref("projects", &project_id, 1)),
                    name: "Atlas".to_owned(),
                    ..Default::default()
                });
                let (mission_id, root_id) =
                    create_mission_in_tx(tx, &project_id, "Nightly triage", false);
                pin_agent(tx, &root_id);

                let now_ms = tx.now.timestamp_millis();
                let ok_task_id = "sched-ok".to_owned();
                tx.put(v1::ScheduledTask {
                    id: ok_task_id.clone(),
                    project_id: project_id.clone(),
                    bound_mission_id: Some(mission_id.clone()),
                    title: "Nightly triage".to_owned(),
                    prompt: "Check open issues".to_owned(),
                    trigger: Some(interval_trigger()),
                    enabled: true,
                    fresh_session: false,
                    next_run_at_ms: Some(now_ms + 3_600_000),
                    last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    revision: 1,
                    ..Default::default()
                });

                let fail_task_id = "sched-fail".to_owned();
                tx.put(v1::ScheduledTask {
                    id: fail_task_id.clone(),
                    project_id: project_id.clone(),
                    bound_mission_id: None,
                    title: "Unroutable sweep".to_owned(),
                    prompt: "Run sweep".to_owned(),
                    trigger: Some(interval_trigger()),
                    enabled: true,
                    fresh_session: true,
                    next_run_at_ms: Some(now_ms + 3_600_000),
                    last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    revision: 1,
                    ..Default::default()
                });
                Ok((project_id, mission_id, ok_task_id, fail_task_id))
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("seed");

    for expected_run in 1..=2 {
        let tid = ok_task_id.clone();
        let outcome = store
            .run(move |writer| {
                writer.internal(move |tx| {
                    let now_ms = tx.now.timestamp_millis();
                    fire_task_at_ms(tx, &tid, now_ms, true)
                })
            })
            .await
            .expect("run")
            .expect("storage")
            .expect("fire")
            .expect("fired");
        assert_eq!(outcome.mission_id.as_deref(), Some(mission_id.as_str()));
        assert_eq!(activity_rows(&store).len(), expected_run);
        assert_subject_names_revision(&store, &ok_task_id);
    }

    let started = activity_rows(&store);
    assert_eq!(started.len(), 2);
    let prefix = format!("{ok_task_id}#");
    for row in &started {
        assert_eq!(row.kind, Some(v1::ActivityKind::ScheduledRunStarted as i32));
        assert_eq!(row.severity, Some(v1::ActivitySeverity::Info as i32));
        let subject = row.subject.as_ref().expect("subject");
        assert_eq!(subject.kind, "schedule_run");
        assert!(subject.id.starts_with(&prefix));
        assert_eq!(row.subject_title, "Nightly triage");
        assert_eq!(row.detail, "started");
        assert!(row.mission_id.is_none());
        assert_eq!(row.project_id.as_deref(), Some(project_id.as_str()));
    }
    assert_ne!(
        started[0].subject.as_ref().map(|r| &r.id),
        started[1].subject.as_ref().map(|r| &r.id)
    );

    let tid = fail_task_id.clone();
    let outcome = store
        .run(move |writer| {
            writer.internal(move |tx| {
                let now_ms = tx.now.timestamp_millis();
                fire_task_at_ms(tx, &tid, now_ms, true)
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("fire")
        .expect("fired");
    assert!(outcome.mission_id.is_none());

    let rows = activity_rows(&store);
    assert_eq!(rows.len(), 3);
    let failed = rows.last().expect("failed row");
    assert_eq!(
        failed.kind,
        Some(v1::ActivityKind::ScheduledRunFailed as i32)
    );
    assert_eq!(failed.severity, Some(v1::ActivitySeverity::Error as i32));
    let subject = failed.subject.as_ref().expect("subject");
    assert_eq!(subject.kind, "schedule_run");
    assert_subject_names_revision(&store, &fail_task_id);
    assert_eq!(failed.subject_title, "Unroutable sweep");
    assert_eq!(failed.detail, "no_route");
    assert!(failed.mission_id.is_none());
    assert_eq!(failed.project_id.as_deref(), Some(project_id.as_str()));

    store.shutdown();
}

#[tokio::test]
async fn rearmed_once_schedule_produces_distinct_subjects() {
    let dir = TempDir::new("sched-once-rearm");
    let store = open_store(&dir);

    let task_id = store
        .run(|writer| {
            writer.internal(|tx| {
                tx.put(v1::Project {
                    r#ref: Some(tx.make_ref("projects", "proj-once", 1)),
                    name: "Atlas".to_owned(),
                    ..Default::default()
                });
                let (mission_id, root_id) =
                    create_mission_in_tx(tx, "proj-once", "One-shot thread", false);
                pin_agent(tx, &root_id);
                let now_ms = tx.now.timestamp_millis();
                let id = "sched-once".to_owned();
                tx.put(v1::ScheduledTask {
                    id: id.clone(),
                    project_id: "proj-once".to_owned(),
                    bound_mission_id: Some(mission_id),
                    title: "One-shot triage".to_owned(),
                    prompt: "Run once".to_owned(),
                    trigger: Some(once_trigger(now_ms + 60_000)),
                    enabled: true,
                    fresh_session: false,
                    next_run_at_ms: Some(now_ms + 60_000),
                    last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    revision: 1,
                    ..Default::default()
                });
                Ok(id)
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("seed");

    // First run exhausts the one-shot.
    let tid = task_id.clone();
    store
        .run(move |writer| {
            writer.internal(move |tx| {
                let now_ms = tx.now.timestamp_millis();
                let fired = fire_task_at_ms(tx, &tid, now_ms, true)?;
                assert!(fired.is_some());
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("first fire");

    // Re-arm with a new future Once trigger (resets run_count to 0) and fire again.
    let tid = task_id.clone();
    store
        .run(move |writer| {
            writer.internal(move |tx| {
                let now_ms = tx.now.timestamp_millis();
                let _ = decide_upsert(
                    tx,
                    &v1::UpsertScheduledTaskRequest {
                        scheduled_task_id: Some(tid.clone()),
                        trigger: Some(once_trigger(now_ms + 120_000)),
                        enabled: Some(true),
                        ..Default::default()
                    },
                )?;
                assert_eq!(
                    tx.get::<v1::ScheduledTask>(&tid).expect("task").run_count,
                    0
                );
                let fired = fire_task_at_ms(tx, &tid, now_ms, true)?;
                assert!(fired.is_some());
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("rearm and second fire");

    let rows = activity_rows(&store);
    assert_eq!(rows.len(), 2);
    let prefix = format!("{task_id}#");
    let first = rows[0].subject.as_ref().expect("first subject");
    let second = rows[1].subject.as_ref().expect("second subject");
    assert_eq!(first.kind, "schedule_run");
    assert_eq!(second.kind, "schedule_run");
    assert!(first.id.starts_with(&prefix));
    assert!(second.id.starts_with(&prefix));
    assert_ne!(first.id, second.id);

    store.shutdown();
}

#[tokio::test]
async fn schedule_bound_to_imported_thread_is_host_readers_for_success_and_failure() {
    let dir = TempDir::new("sched-imported-audience");
    let store = open_store(&dir);

    let (ok_id, fail_id) = store
        .run(|writer| {
            writer.internal(|tx| {
                tx.put(v1::Project {
                    r#ref: Some(tx.make_ref("projects", "proj-imp", 1)),
                    name: "Atlas".to_owned(),
                    ..Default::default()
                });
                let (ok_mission, ok_root) =
                    create_mission_in_tx(tx, "proj-imp", "Secret imported thread", false);
                pin_agent(tx, &ok_root);
                let (fail_mission, _fail_root) =
                    create_mission_in_tx(tx, "proj-imp", "Secret unpinned thread", false);

                let origin = encode_import_origin(&ImportOrigin {
                    import_id: "manifest-imp".to_owned(),
                    creator: "device-alice".to_owned(),
                })
                .expect("encode origin");
                set_meta(
                    tx.sql(),
                    &import_origin_key(v1::Mission::KIND, &ok_mission),
                    &origin,
                )
                .map_err(db_rejection)?;
                set_meta(
                    tx.sql(),
                    &import_origin_key(v1::Mission::KIND, &fail_mission),
                    &origin,
                )
                .map_err(db_rejection)?;

                let now_ms = tx.now.timestamp_millis();
                for (id, mid, title) in [
                    ("sched-imp-ok", ok_mission, "Imported ok"),
                    ("sched-imp-fail", fail_mission, "Imported fail"),
                ] {
                    tx.put(v1::ScheduledTask {
                        id: id.to_owned(),
                        project_id: "proj-imp".to_owned(),
                        bound_mission_id: Some(mid),
                        title: title.to_owned(),
                        prompt: "Run".to_owned(),
                        trigger: Some(interval_trigger()),
                        enabled: true,
                        fresh_session: false,
                        next_run_at_ms: Some(now_ms + 3_600_000),
                        last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
                        created_at_ms: now_ms,
                        updated_at_ms: now_ms,
                        revision: 1,
                        ..Default::default()
                    });
                }
                Ok(("sched-imp-ok".to_owned(), "sched-imp-fail".to_owned()))
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("seed");

    store
        .run(move |writer| {
            writer.internal(move |tx| {
                let now_ms = tx.now.timestamp_millis();
                let ok = fire_task_at_ms(tx, &ok_id, now_ms, true)?.expect("ok fired");
                assert!(ok.mission_id.is_some());
                let fail = fire_task_at_ms(tx, &fail_id, now_ms, true)?.expect("fail fired");
                assert!(fail.mission_id.is_none());
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("fire both");

    let rows = activity_rows(&store);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].kind,
        Some(v1::ActivityKind::ScheduledRunStarted as i32)
    );
    assert_eq!(
        rows[1].kind,
        Some(v1::ActivityKind::ScheduledRunFailed as i32)
    );
    for row in &rows {
        assert_eq!(row.audience, Some(v1::ActivityAudience::HostReaders as i32));
        assert!(row.principal_id.is_empty());
        assert!(row.mission_id.is_none());
        assert!(row.mission_title.is_empty());
        assert!(row.agent_id.is_none());
        assert!(row.agent_title.is_empty());
        assert_eq!(row.project_id.as_deref(), Some("proj-imp"));
    }

    store.shutdown();
}

#[tokio::test]
async fn schedule_saved_at_next_revision_before_flush_keeps_dispatched_revision() {
    let dir = TempDir::new("sched-rev-before-flush");
    let store = open_store(&dir);

    let task_id = store
        .run(|writer| {
            writer.internal(|tx| {
                tx.put(v1::Project {
                    r#ref: Some(tx.make_ref("projects", "proj-rev", 1)),
                    name: "Atlas".to_owned(),
                    ..Default::default()
                });
                let (mission_id, root_id) =
                    create_mission_in_tx(tx, "proj-rev", "Revision thread", false);
                pin_agent(tx, &root_id);
                let now_ms = tx.now.timestamp_millis();
                let id = "sched-rev".to_owned();
                tx.put(v1::ScheduledTask {
                    id: id.clone(),
                    project_id: "proj-rev".to_owned(),
                    bound_mission_id: Some(mission_id),
                    title: "Revision triage".to_owned(),
                    prompt: "Check revision".to_owned(),
                    trigger: Some(interval_trigger()),
                    enabled: true,
                    fresh_session: false,
                    next_run_at_ms: Some(now_ms + 3_600_000),
                    last_run_status: Some(v1::ScheduledTaskRunStatus::Never as i32),
                    created_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    revision: 1,
                    ..Default::default()
                });
                Ok(id)
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("seed");

    let tid = task_id.clone();
    store
        .run(move |writer| {
            writer.internal(move |tx| {
                let now_ms = tx.now.timestamp_millis();
                let fired = fire_task_at_ms(tx, &tid, now_ms, true)?;
                assert!(fired.is_some());
                assert_eq!(tx.get::<v1::ScheduledTask>(&tid).expect("task").revision, 2);
                let _ = decide_upsert(
                    tx,
                    &v1::UpsertScheduledTaskRequest {
                        scheduled_task_id: Some(tid.clone()),
                        title: Some("Revision triage updated".to_owned()),
                        ..Default::default()
                    },
                )?;
                assert_eq!(tx.get::<v1::ScheduledTask>(&tid).expect("task").revision, 3);
                Ok(())
            })
        })
        .await
        .expect("run")
        .expect("storage")
        .expect("fire and save");

    let rows = activity_rows(&store);
    assert_eq!(rows.len(), 1);
    let subject = rows[0].subject.as_ref().expect("subject");
    assert_eq!(subject.kind, "schedule_run");
    assert_eq!(subject.id, format!("{task_id}#2"));
    let latest_rev = store
        .state
        .read()
        .get::<v1::ScheduledTask>(&task_id)
        .expect("task")
        .revision;
    assert_eq!(latest_rev, 3);

    store.shutdown();
}
