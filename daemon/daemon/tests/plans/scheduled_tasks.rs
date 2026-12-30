// SPDX-License-Identifier: AGPL-3.0-only

#[path = "scheduled_tasks/regressions.rs"]
mod regressions;

use std::sync::Arc;
use std::time::Duration;

use crate::common;
use akort_client::{
    AkortStore, BackendMode, DeviceScope, GrpcAuth, InterestPhase, StoreSnapshot, connect_with_auth,
};
use akort_daemon_kernel::clock::{Clock, ManualClock};
use akort_daemon_kernel::outbox::OUTBOX_KIND_SEND;
use akort_daemon_kernel::state::{AgentMeta, MissionMeta};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::ids;
use akort_daemon_supervisor::schedule_loop::{self, run_due};
use akort_proto::v1;
use akort_rpc::v1::schedule_service_client::ScheduleServiceClient;
use chrono::{DateTime, TimeZone, Utc};
use common::*;

const SUCCEEDED: Option<i32> = Some(v1::ScheduledTaskRunStatus::Succeeded as i32);

fn base_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0)
        .single()
        .expect("valid UTC timestamp")
}

fn interval_trigger(every_ms: u64) -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(v1::scheduled_task_trigger::Kind::Interval(
            v1::IntervalTrigger { every_ms },
        )),
    }
}

fn fixed_time_trigger(
    time_of_day: &str,
    weekdays: Vec<u32>,
    timezone: &str,
) -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(v1::scheduled_task_trigger::Kind::FixedTime(
            v1::FixedTimeTrigger {
                time_of_day: time_of_day.to_owned(),
                weekdays,
                timezone: timezone.to_owned(),
            },
        )),
    }
}

fn cron_trigger(expression: &str, timezone: &str) -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(v1::scheduled_task_trigger::Kind::Cron(v1::CronTrigger {
            expression: expression.to_owned(),
            timezone: timezone.to_owned(),
        })),
    }
}

fn once_trigger(run_at_ms: i64) -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(v1::scheduled_task_trigger::Kind::Once(v1::OnceTrigger {
            run_at_ms,
        })),
    }
}

fn upsert_req(
    title: &str,
    prompt: &str,
    trigger: v1::ScheduledTaskTrigger,
) -> v1::UpsertScheduledTaskRequest {
    v1::UpsertScheduledTaskRequest {
        meta: meta(local(), 0),
        project_id: Some(ids::PROJECT_ATLAS.to_owned()),
        title: Some(title.to_owned()),
        prompt: Some(prompt.to_owned()),
        trigger: Some(trigger),
        enabled: Some(true),
        ..Default::default()
    }
}

async fn submit_upsert(daemon: &AkortDaemon, req: v1::UpsertScheduledTaskRequest) -> v1::Receipt {
    daemon
        .submit(&owner(), req)
        .await
        .expect("submit upsert_scheduled_task")
}

async fn create_task(daemon: &AkortDaemon, req: v1::UpsertScheduledTaskRequest) -> String {
    let receipt = submit_upsert(daemon, req).await;
    assert_accepted(&receipt);
    receipt.result.expect("task ref").id
}

fn get_task(daemon: &AkortDaemon, id: &str) -> v1::ScheduledTask {
    daemon.read(|s| {
        s.get::<v1::ScheduledTask>(id)
            .cloned()
            .expect("scheduled task")
    })
}

fn get_mission(daemon: &AkortDaemon, id: &str) -> v1::Mission {
    daemon.read(|s| s.get::<v1::Mission>(id).cloned().expect("mission"))
}

fn outbox_send_count(daemon: &AkortDaemon, target_agent_id: &str) -> i64 {
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger");
    conn.query_row(
        "SELECT COUNT(*) FROM outbox WHERE kind = ?1 AND target_id = ?2",
        rusqlite::params![OUTBOX_KIND_SEND, target_agent_id],
        |row| row.get(0),
    )
    .expect("count outbox send rows")
}

fn root_transcript_texts(daemon: &AkortDaemon, root_agent_id: &str) -> Vec<String> {
    let thread_id = daemon.read(|s| {
        let root = s.get::<v1::Agent>(root_agent_id).expect("root agent");
        root.thread_id.clone()
    });
    let rows = daemon.transcript_rows(&thread_id).expect("rows");
    rows.into_iter()
        .filter_map(|item| match item.body {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text),
            _ => None,
        })
        .collect()
}

async fn seed_live_mission(daemon: &AkortDaemon, project_id: &str) -> (String, String) {
    let project_id = project_id.to_owned();
    daemon
        .host(move |tx| {
            let stages = tx.make_ref("stages", "guided", 1);
            let mission_id = tx.next_id("mission");
            let root_id = tx.next_id("agent");
            let env = tx.env.to_owned();
            tx.internal().missions.insert(
                mission_id.clone(),
                MissionMeta {
                    owner_epoch: 1,
                    owner_environment_id: env.clone(),
                    checkpoint: None,
                    runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
                    ..Default::default()
                },
            );
            let counts = v1::AgentCounts {
                waiting: 1,
                ..Default::default()
            };
            // Emit the mission before its root agent so event_scope resolves project_id on the agent.
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", &mission_id, 1)),
                project_id,
                root_id: root_id.clone(),
                title: "Bound Mission".to_owned(),
                owner_epoch: 1,
                archived: false,
                stage_ref: Some(stages.clone()),
                pause_phase: Some(v1::PausePhase::Live as i32),
                counts: Some(counts),
                ..Default::default()
            });
            tx.internal().agents.insert(
                root_id.clone(),
                AgentMeta {
                    mission_id: mission_id.clone(),
                    turn_id: format!("turn-{root_id}-1"),
                    turn_settled: true,
                    ..Default::default()
                },
            );
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &root_id, 1)),
                thread_id: format!("thread-{root_id}"),
                title: "Coordinator".to_owned(),
                role_key: "coordinator".to_owned(),
                state: Some(v1::AgentState::Waiting as i32),
                stage_ref: Some(stages),
                execution_environment_id: env,
                ..Default::default()
            });
            Ok((mission_id, root_id))
        })
        .await
        .expect("host")
        .expect("seed mission")
}

async fn until_store(
    store: &AkortStore,
    pred: impl Fn(&StoreSnapshot) -> bool + Send + 'static,
) -> Arc<StoreSnapshot> {
    tokio::time::timeout(Duration::from_secs(10), store.wait_for(pred))
        .await
        .expect("timed out waiting for store snapshot")
        .expect("store closed")
}

fn live_env(snapshot: &StoreSnapshot) -> bool {
    snapshot
        .interest("environment")
        .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
}

#[tokio::test]
async fn fires_all_four_trigger_types_deterministically_and_enqueues_outbox() {
    let dir = TestDir::new("sched-all-triggers");
    let t0 = base_time(); // Monday 2026-06-01 12:00:00 UTC (08:00 EDT)
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    let interval_id = create_task(
        &daemon,
        upsert_req("Interval 2h", "ping interval", interval_trigger(7_200_000)),
    )
    .await;
    let fixed_id = create_task(
        &daemon,
        upsert_req(
            "Fixed Mon/Wed NY",
            "ping fixed",
            fixed_time_trigger("09:30", vec![1, 3], "America/New_York"),
        ),
    )
    .await;
    let cron_id = create_task(
        &daemon,
        upsert_req(
            "Cron :15 q2h",
            "ping cron",
            cron_trigger("15 */2 * * *", "UTC"),
        ),
    )
    .await;
    let once_at = t0 + chrono::Duration::minutes(3);
    let once_id = create_task(
        &daemon,
        upsert_req(
            "Once 3m",
            "ping once",
            once_trigger(once_at.timestamp_millis()),
        ),
    )
    .await;

    let expected_fixed_1 = Utc
        .with_ymd_and_hms(2026, 6, 1, 13, 30, 0)
        .single()
        .expect("fixed 1");
    let expected_fixed_2 = Utc
        .with_ymd_and_hms(2026, 6, 3, 13, 30, 0)
        .single()
        .expect("fixed 2");
    let expected_cron_1 = Utc
        .with_ymd_and_hms(2026, 6, 1, 12, 15, 0)
        .single()
        .expect("cron 1");
    let expected_cron_2 = Utc
        .with_ymd_and_hms(2026, 6, 1, 14, 15, 0)
        .single()
        .expect("cron 2");

    assert_eq!(run_due(&daemon, clock.now()).await, 0);

    // Fire Once at t0 + 3m.
    clock.set(once_at);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    let once = get_task(&daemon, &once_id);
    assert_eq!(once.run_count, 1);
    assert_eq!(once.last_run_at_ms, Some(once_at.timestamp_millis()));
    assert_eq!(once.last_run_status, SUCCEEDED);
    assert!(!once.enabled);
    assert_eq!(once.next_run_at_ms, None);
    let once_mission = get_mission(&daemon, once.last_run_mission_id.as_deref().expect("mid"));
    assert_eq!(outbox_send_count(&daemon, &once_mission.root_id), 1);

    // Fire Cron at 12:15 UTC; next advances strictly past now to 14:15 UTC.
    clock.set(expected_cron_1);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    let cron = get_task(&daemon, &cron_id);
    assert_eq!(cron.run_count, 1);
    assert_eq!(
        cron.last_run_at_ms,
        Some(expected_cron_1.timestamp_millis())
    );
    assert_eq!(cron.last_run_status, SUCCEEDED);
    assert_eq!(
        cron.next_run_at_ms,
        Some(expected_cron_2.timestamp_millis())
    );
    let cron_mission = get_mission(&daemon, cron.last_run_mission_id.as_deref().expect("mid"));
    assert_eq!(outbox_send_count(&daemon, &cron_mission.root_id), 1);

    // Fire FixedTime at Mon 09:30 EDT (13:30 UTC); next skips Tuesday to Wed 09:30 EDT.
    clock.set(expected_fixed_1);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    let fixed = get_task(&daemon, &fixed_id);
    assert_eq!(fixed.run_count, 1);
    assert_eq!(
        fixed.last_run_at_ms,
        Some(expected_fixed_1.timestamp_millis())
    );
    assert_eq!(fixed.last_run_status, SUCCEEDED);
    assert_eq!(
        fixed.next_run_at_ms,
        Some(expected_fixed_2.timestamp_millis())
    );
    let fixed_mission = get_mission(&daemon, fixed.last_run_mission_id.as_deref().expect("mid"));
    assert_eq!(outbox_send_count(&daemon, &fixed_mission.root_id), 1);

    // Fire Interval at t0 + 2h (14:00 UTC).
    let interval_at = t0 + chrono::Duration::hours(2);
    clock.set(interval_at);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    let interval = get_task(&daemon, &interval_id);
    assert_eq!(interval.run_count, 1);
    assert_eq!(
        interval.last_run_at_ms,
        Some(interval_at.timestamp_millis())
    );
    assert_eq!(interval.last_run_status, SUCCEEDED);
    assert_eq!(
        interval.next_run_at_ms,
        Some((interval_at + chrono::Duration::hours(2)).timestamp_millis())
    );
    let interval_mission = get_mission(
        &daemon,
        interval.last_run_mission_id.as_deref().expect("mid"),
    );
    assert_eq!(outbox_send_count(&daemon, &interval_mission.root_id), 1);

    shutdown(daemon);
}

#[tokio::test]
async fn run_due_twice_at_same_timestamp_does_not_double_fire() {
    let dir = TestDir::new("sched-no-double");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    let id = create_task(
        &daemon,
        upsert_req("Every 5m", "check once", interval_trigger(300_000)),
    )
    .await;

    let due = t0 + chrono::Duration::minutes(5);
    clock.set(due);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    assert_eq!(run_due(&daemon, clock.now()).await, 0);

    let task = get_task(&daemon, &id);
    assert_eq!(task.run_count, 1);
    assert_eq!(task.last_run_status, SUCCEEDED);
    assert_eq!(
        task.next_run_at_ms,
        Some((due + chrono::Duration::minutes(5)).timestamp_millis())
    );

    shutdown(daemon);
}

#[tokio::test]
async fn restart_recovery_fires_once_without_missed_occurrence_storm() {
    let dir = TestDir::new("sched-restart");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    let id = create_task(
        &daemon,
        upsert_req("Every 5m", "recover cleanly", interval_trigger(300_000)),
    )
    .await;
    shutdown(daemon);

    // Offline for 5 hours (60 intervals); reopening must fire exactly once.
    let later = t0 + chrono::Duration::hours(5);
    let clock2 = Arc::new(ManualClock::new(later));
    let reopened = open_seeded(&dir, clock2.clone());

    assert_eq!(
        schedule_loop::earliest_next_run_ms(&reopened),
        Some((t0 + chrono::Duration::minutes(5)).timestamp_millis())
    );
    assert_eq!(run_due(&reopened, clock2.now()).await, 1);
    assert_eq!(run_due(&reopened, clock2.now()).await, 0);

    let task = get_task(&reopened, &id);
    assert_eq!(task.run_count, 1);
    assert_eq!(task.last_run_at_ms, Some(later.timestamp_millis()));
    assert_eq!(task.last_run_status, SUCCEEDED);
    assert_eq!(
        task.next_run_at_ms,
        Some((later + chrono::Duration::minutes(5)).timestamp_millis())
    );

    let mission = get_mission(&reopened, task.last_run_mission_id.as_deref().expect("mid"));
    assert_eq!(outbox_send_count(&reopened, &mission.root_id), 1);

    shutdown(reopened);
}

#[tokio::test]
async fn once_trigger_auto_disables_and_does_not_refire() {
    let dir = TestDir::new("sched-once");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    let fire_at = t0 + chrono::Duration::minutes(2);
    let id = create_task(
        &daemon,
        upsert_req(
            "One shot",
            "fire once",
            once_trigger(fire_at.timestamp_millis()),
        ),
    )
    .await;

    let past = fire_at + chrono::Duration::minutes(1);
    clock.set(past);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    let task = get_task(&daemon, &id);
    assert_eq!(task.run_count, 1);
    assert!(!task.enabled);
    assert_eq!(task.next_run_at_ms, None);

    clock.advance(chrono::Duration::hours(1));
    assert_eq!(run_due(&daemon, clock.now()).await, 0);
    assert_eq!(get_task(&daemon, &id).run_count, 1);

    shutdown(daemon);
}

#[tokio::test]
async fn max_iterations_auto_disables_after_limit() {
    let dir = TestDir::new("sched-max-iter");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    let mut req = upsert_req("Capped", "run twice", interval_trigger(60_000));
    req.max_iterations = Some(2);
    let id = create_task(&daemon, req).await;

    let t1 = t0 + chrono::Duration::minutes(1);
    clock.set(t1);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    let after1 = get_task(&daemon, &id);
    assert_eq!(after1.run_count, 1);
    assert!(after1.enabled);
    assert!(after1.next_run_at_ms.is_some());

    let t2 = t1 + chrono::Duration::minutes(1);
    clock.set(t2);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    let after2 = get_task(&daemon, &id);
    assert_eq!(after2.run_count, 2);
    assert!(!after2.enabled);
    assert_eq!(after2.next_run_at_ms, None);

    let t3 = t2 + chrono::Duration::minutes(1);
    clock.set(t3);
    assert_eq!(run_due(&daemon, clock.now()).await, 0);
    assert_eq!(get_task(&daemon, &id).run_count, 2);

    shutdown(daemon);
}

#[tokio::test]
async fn run_now_fires_early_is_idempotent_and_enforces_limits() {
    let dir = TestDir::new("sched-run-now");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    let mut capped_req = upsert_req("Hourly capped", "ping", interval_trigger(3_600_000));
    capped_req.max_iterations = Some(2);
    let capped_id = create_task(&daemon, capped_req).await;

    // Same client_request_id replays the receipt without double-firing.
    let shared_rid = rid();
    let run_req = v1::RunScheduledTaskNowRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: shared_rid.clone(),
            target: Some(local()),
            expected_revision: 0,
            device_id: owner().device,
        }),
        scheduled_task_id: capped_id.clone(),
    };
    let r1 = daemon
        .submit(&owner(), run_req.clone())
        .await
        .expect("run now 1");
    assert_accepted(&r1);
    let r2 = daemon
        .submit(&owner(), run_req)
        .await
        .expect("run now replay");
    assert_accepted(&r2);
    assert_eq!(r1.revision, r2.revision);

    let after1 = get_task(&daemon, &capped_id);
    assert_eq!(after1.run_count, 1);
    assert_eq!(after1.last_run_at_ms, Some(t0.timestamp_millis()));
    assert_eq!(after1.last_run_status, SUCCEEDED);
    assert!(after1.last_run_mission_id.is_some());
    assert!(after1.enabled);
    assert_eq!(
        after1.next_run_at_ms,
        Some((t0 + chrono::Duration::hours(1)).timestamp_millis())
    );

    // Distinct request_id hits max_iterations=2 and auto-disables.
    let r3 = daemon
        .submit(
            &owner(),
            v1::RunScheduledTaskNowRequest {
                meta: meta(local(), 0),
                scheduled_task_id: capped_id.clone(),
            },
        )
        .await
        .expect("run now 2");
    assert_accepted(&r3);
    let after2 = get_task(&daemon, &capped_id);
    assert_eq!(after2.run_count, 2);
    assert!(!after2.enabled);
    assert_eq!(after2.next_run_at_ms, None);

    // Once task run early also auto-disables.
    let once_id = create_task(
        &daemon,
        upsert_req(
            "Once future",
            "ping once",
            once_trigger((t0 + chrono::Duration::hours(2)).timestamp_millis()),
        ),
    )
    .await;
    let r_once = daemon
        .submit(
            &owner(),
            v1::RunScheduledTaskNowRequest {
                meta: meta(local(), 0),
                scheduled_task_id: once_id.clone(),
            },
        )
        .await
        .expect("run once now");
    assert_accepted(&r_once);
    let once_after = get_task(&daemon, &once_id);
    assert_eq!(once_after.run_count, 1);
    assert!(!once_after.enabled);
    assert_eq!(once_after.next_run_at_ms, None);

    shutdown(daemon);
}

#[tokio::test]
async fn pause_resume_and_reject_reenable_expired_once() {
    let dir = TestDir::new("sched-pause-resume");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    let id = create_task(
        &daemon,
        upsert_req("Pausable", "ping", interval_trigger(60_000)),
    )
    .await;

    let pause = submit_upsert(
        &daemon,
        v1::UpsertScheduledTaskRequest {
            meta: meta(local(), 0),
            scheduled_task_id: Some(id.clone()),
            enabled: Some(false),
            ..Default::default()
        },
    )
    .await;
    assert_accepted(&pause);
    assert!(!get_task(&daemon, &id).enabled);
    assert_eq!(get_task(&daemon, &id).next_run_at_ms, None);

    let later = t0 + chrono::Duration::minutes(10);
    clock.set(later);
    assert_eq!(run_due(&daemon, clock.now()).await, 0);
    assert_eq!(get_task(&daemon, &id).run_count, 0);

    let resume = submit_upsert(
        &daemon,
        v1::UpsertScheduledTaskRequest {
            meta: meta(local(), 0),
            scheduled_task_id: Some(id.clone()),
            enabled: Some(true),
            ..Default::default()
        },
    )
    .await;
    assert_accepted(&resume);
    let resumed = get_task(&daemon, &id);
    assert!(resumed.enabled);
    assert_eq!(
        resumed.next_run_at_ms,
        Some((later + chrono::Duration::minutes(1)).timestamp_millis())
    );

    clock.set(later + chrono::Duration::minutes(1));
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    assert_eq!(get_task(&daemon, &id).run_count, 1);

    // Expired Once task cannot be re-enabled.
    let once_at = later + chrono::Duration::minutes(1) + chrono::Duration::seconds(20);
    let once_id = create_task(
        &daemon,
        upsert_req(
            "Expiring once",
            "bye",
            once_trigger(once_at.timestamp_millis()),
        ),
    )
    .await;
    clock.set(once_at + chrono::Duration::seconds(5));
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    assert!(!get_task(&daemon, &once_id).enabled);

    let rejected = submit_upsert(
        &daemon,
        v1::UpsertScheduledTaskRequest {
            meta: meta(local(), 0),
            scheduled_task_id: Some(once_id),
            enabled: Some(true),
            ..Default::default()
        },
    )
    .await;
    assert_rejected(&rejected, v1::IssueCode::InvalidArgument);

    shutdown(daemon);
}

#[tokio::test]
async fn bound_mission_archived_fallback_and_fresh_session_routing() {
    let dir = TestDir::new("sched-routing");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    let (bound_mid, bound_root) = seed_live_mission(&daemon, ids::PROJECT_ATLAS).await;
    let (archived_mid, _archived_root) = seed_live_mission(&daemon, ids::PROJECT_ATLAS).await;

    let mut bound_req = upsert_req("Bound live", "prompt-bound", interval_trigger(60_000));
    bound_req.bound_mission_id = Some(bound_mid.clone());
    bound_req.fresh_session = Some(false);
    let bound_id = create_task(&daemon, bound_req).await;

    let mut arch_req = upsert_req("Bound archived", "prompt-arch", interval_trigger(60_000));
    arch_req.bound_mission_id = Some(archived_mid.clone());
    arch_req.fresh_session = Some(false);
    let arch_id = create_task(&daemon, arch_req).await;

    let mut fresh_req = upsert_req("Fresh override", "prompt-fresh", interval_trigger(60_000));
    fresh_req.bound_mission_id = Some(bound_mid.clone());
    fresh_req.fresh_session = Some(true);
    let fresh_id = create_task(&daemon, fresh_req).await;

    // Archive the second mission after binding so firing must fall back to a new mission.
    let arch_mid_clone = archived_mid.clone();
    daemon
        .host(move |tx| {
            let mut m = tx
                .get::<v1::Mission>(&arch_mid_clone)
                .cloned()
                .expect("mission");
            m.archived = true;
            tx.put(m);
            Ok(())
        })
        .await
        .expect("host")
        .expect("archive mission");

    clock.set(t0 + chrono::Duration::minutes(1));
    assert_eq!(run_due(&daemon, clock.now()).await, 3);

    let bound_task = get_task(&daemon, &bound_id);
    assert_eq!(
        bound_task.last_run_mission_id.as_deref(),
        Some(bound_mid.as_str())
    );
    assert!(
        root_transcript_texts(&daemon, &bound_root)
            .iter()
            .any(|t| t == "prompt-bound")
    );
    assert_eq!(outbox_send_count(&daemon, &bound_root), 1);

    let arch_task = get_task(&daemon, &arch_id);
    let fallback_mid = arch_task.last_run_mission_id.expect("fallback mission");
    assert_ne!(fallback_mid, archived_mid);
    assert!(!get_mission(&daemon, &fallback_mid).archived);

    let fresh_task = get_task(&daemon, &fresh_id);
    let fresh_mid = fresh_task.last_run_mission_id.expect("fresh mission");
    assert_ne!(fresh_mid, bound_mid);
    assert_ne!(fresh_mid, fallback_mid);

    shutdown(daemon);
}

#[tokio::test]
async fn live_grpc_schedule_service_and_store_sync_round_trip() {
    let dir = TestDir::new("sched-grpc-store");
    let device = "desktop-local".to_owned();
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_clock(clock())
            .with_atlas_seed()
            .with_account_providers(akort_daemon_harness::test_support::account_port())
            .with_trusted_local_device(Some(device.clone())),
    )
    .expect("open daemon");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let http_endpoint = format!("http://{addr}");
    let grpc_endpoint = format!("grpc://{addr}");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));

    let channel = tonic::transport::Endpoint::from_shared(http_endpoint)
        .expect("endpoint")
        .connect()
        .await
        .expect("connect tonic");
    let mut rpc = ScheduleServiceClient::with_interceptor(channel, owner_auth(&daemon));

    let auth = GrpcAuth::new("owner", &device, daemon.owner_session_token());
    let connected = connect_with_auth(
        BackendMode::parse(&grpc_endpoint).expect("mode"),
        Some(auth),
    )
    .await
    .expect("connect akort-client");
    let store = AkortStore::new(
        connected.client,
        DeviceScope {
            environment_id: ids::ENV_LOCAL.to_owned(),
            principal_id: "principal-owner".to_owned(),
            device_id: device,
        },
    );
    store.open_environment_interest();
    store.start();
    until_store(&store, live_env).await;

    let created = rpc
        .upsert_scheduled_task(upsert_req(
            "gRPC task",
            "hello sync",
            interval_trigger(120_000),
        ))
        .await
        .expect("upsert rpc")
        .into_inner();
    assert_accepted(&created);
    let task_id = created.result.expect("task ref").id;

    let tid = task_id.clone();
    let snap = until_store(&store, move |s| s.scheduled_tasks.contains_key(&tid)).await;
    assert_eq!(snap.scheduled_tasks[&task_id].title, "gRPC task");
    assert_eq!(snap.scheduled_tasks[&task_id].revision, 1);

    let listed = rpc
        .list_scheduled_tasks(v1::ListScheduledTasksRequest {
            project_id: Some(ids::PROJECT_ATLAS.to_owned()),
            enabled_only: Some(true),
            ..Default::default()
        })
        .await
        .expect("list rpc")
        .into_inner();
    assert_eq!(listed.rows.len(), 1);
    assert_eq!(listed.rows[0].id, task_id);

    let ran = rpc
        .run_scheduled_task_now(v1::RunScheduledTaskNowRequest {
            meta: meta(local(), 0),
            scheduled_task_id: task_id.clone(),
        })
        .await
        .expect("run now rpc")
        .into_inner();
    assert_accepted(&ran);

    let tid = task_id.clone();
    let snap = until_store(&store, move |s| {
        s.scheduled_tasks
            .get(&tid)
            .is_some_and(|t| t.run_count == 1 && t.last_run_status == SUCCEEDED)
    })
    .await;
    assert!(snap.scheduled_tasks[&task_id].last_run_mission_id.is_some());

    let deleted = rpc
        .delete_scheduled_task(v1::DeleteScheduledTaskRequest {
            meta: meta(local(), 0),
            scheduled_task_id: task_id.clone(),
        })
        .await
        .expect("delete rpc")
        .into_inner();
    assert_accepted(&deleted);

    let tid = task_id.clone();
    until_store(&store, move |s| !s.scheduled_tasks.contains_key(&tid)).await;

    store.close();
    let _ = stop.send(());
    server.await.expect("join").expect("serve");
    shutdown(daemon);
}
