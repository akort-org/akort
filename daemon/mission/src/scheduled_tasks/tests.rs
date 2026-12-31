use std::sync::Arc;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::storage::{OpenOptions, Store};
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
                tx.put(v1::Pin {
                    r#ref: Some(tx.make_ref("pins", &root_id, 1)),
                    generation: 1,
                    route: Some(v1::RouteTarget {
                        harness_key: "codex".to_owned(),
                        model_key: "gpt-5".to_owned(),
                        ..Default::default()
                    }),
                    account_key: "acct-1".to_owned(),
                    ..Default::default()
                });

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
        let rows = activity_rows(&store);
        assert_eq!(rows.len(), expected_run);
    }

    let started = activity_rows(&store);
    assert_eq!(started.len(), 2);
    for (idx, row) in started.iter().enumerate() {
        let run = idx + 1;
        assert_eq!(row.kind, Some(v1::ActivityKind::ScheduledRunStarted as i32));
        assert_eq!(row.severity, Some(v1::ActivitySeverity::Info as i32));
        let subject = row.subject.as_ref().expect("subject");
        assert_eq!(subject.kind, "schedule_run");
        assert_eq!(subject.id, format!("{ok_task_id}#{run}"));
        assert_eq!(row.subject_title, "Nightly triage");
        assert_eq!(row.detail, "started");
        assert_eq!(row.mission_id.as_deref(), Some(mission_id.as_str()));
        assert_eq!(row.project_id.as_deref(), Some(project_id.as_str()));
    }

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
    assert_eq!(subject.id, format!("{fail_task_id}#1"));
    assert_eq!(failed.subject_title, "Unroutable sweep");
    assert_eq!(failed.detail, "no_route");
    assert!(failed.mission_id.is_none());
    assert_eq!(failed.project_id.as_deref(), Some(project_id.as_str()));

    store.shutdown();
}
