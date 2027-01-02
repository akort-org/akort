use std::pin::{Pin, pin};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use akort_daemon_mission::scheduled_tasks::test_support::create_mission_in_tx;
use akort_daemon_mission::scheduled_tasks::*;
use akort_proto::v1::{self, scheduled_task_trigger::Kind};
use chrono::{DateTime, TimeZone as _, Utc};
use tokio::sync::watch;

use crate::clock::ManualClock;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::schedule_loop::{
    earliest_next_run_ms, run_due, run_due_with_stop, run_scheduled_tasks_loop,
};
use crate::storage::Accepted;
use crate::test_support::{StillClock, still_pending};

struct TestEnv {
    dir: std::path::PathBuf,
    clock: Arc<ManualClock>,
    daemon: Arc<AkortDaemon>,
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open(dir: &std::path::Path, clock: &Arc<ManualClock>) -> Arc<AkortDaemon> {
    let config = DaemonConfig::new(dir)
        .with_environment("env-sched", "Sched Test")
        .with_clock(clock.clone());
    crate::domain_tests::open(config).unwrap()
}

impl TestEnv {
    async fn new(name: &str, t0: DateTime<Utc>, routable: bool) -> Self {
        let dir = std::env::temp_dir().join(format!("akort-sched-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let clock = Arc::new(ManualClock::new(t0));
        let daemon = open(&dir, &clock);
        daemon
            .host(move |tx| {
                tx.put(v1::Project {
                    r#ref: Some(tx.make_ref("projects", "proj-1", 1)),
                    name: "Project proj-1".to_owned(),
                    ..Default::default()
                });
                if routable {
                    let mut h = akort_daemon_mission::harness::new_harness(
                        tx,
                        "claude",
                        "Claude",
                        "claude",
                        v1::HarnessConnection::Connected,
                    );
                    h.handshake_verified = true;
                    h.permission_reviewed = true;
                    h.account_count = 1;
                    tx.put(h);
                    let _ = akort_daemon_mission::harness::install_models(
                        tx,
                        "claude",
                        "env-sched",
                        &[akort_daemon_mission::harness::DiscoveredModel {
                            model_key: "claude-opus".to_owned(),
                            label: "Claude Opus".to_owned(),
                            efforts: Vec::new(),
                        }],
                    );
                    akort_daemon_mission::harness::project_capabilities(tx, "claude");
                    tx.put(v1::Pool {
                        r#ref: Some(tx.make_ref("pools", "claude-pool", 1)),
                        pool_key: "claude-pool".to_owned(),
                        harness_key: "claude".to_owned(),
                        label: "Claude".to_owned(),
                        account_count: 1,
                    });
                    tx.put(v1::Account {
                        r#ref: Some(tx.make_ref("accounts", "claude-acct-1", 1)),
                        harness_key: "claude".to_owned(),
                        label: "Claude Acct 1".to_owned(),
                        health: Some(v1::AccountHealth::Healthy as i32),
                        status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                        ..Default::default()
                    });
                    tx.internal().accounts.insert(
                        "claude-acct-1".to_owned(),
                        crate::state::AccountMeta {
                            pool_key: "claude-pool".to_owned(),
                            aimd_window: 2,
                            aimd_capacity: 2,
                            ..Default::default()
                        },
                    );
                    crate::routing::accounts::register_source(
                        tx,
                        "claude",
                        "claude-acct-1",
                        "Claude Acct 1",
                        0,
                        crate::routing::accounts::SourceBinding::OwnHome,
                    )
                    .expect("source");
                }
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        Self { dir, clock, daemon }
    }

    async fn seed_mission(&self, archived: bool) -> (String, String) {
        self.daemon
            .host(move |tx| Ok(create_mission_in_tx(tx, "proj-1", "Bound", archived)))
            .await
            .unwrap()
            .unwrap()
    }
}

fn interval(every_ms: u64) -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(Kind::Interval(v1::IntervalTrigger { every_ms })),
    }
}

fn once(run_at_ms: i64) -> v1::ScheduledTaskTrigger {
    v1::ScheduledTaskTrigger {
        kind: Some(Kind::Once(v1::OnceTrigger { run_at_ms })),
    }
}

fn create_req(
    title: &str,
    prompt: &str,
    trigger: v1::ScheduledTaskTrigger,
) -> v1::UpsertScheduledTaskRequest {
    v1::UpsertScheduledTaskRequest {
        project_id: Some("proj-1".to_owned()),
        title: Some(title.to_owned()),
        prompt: Some(prompt.to_owned()),
        trigger: Some(trigger),
        enabled: Some(true),
        ..Default::default()
    }
}

async fn upsert(daemon: &AkortDaemon, req: v1::UpsertScheduledTaskRequest) -> Accepted {
    daemon
        .host(move |tx| decide_upsert(tx, &req))
        .await
        .unwrap()
        .unwrap()
}

const SUCCEEDED: Option<i32> = Some(v1::ScheduledTaskRunStatus::Succeeded as i32);

const FAILED: Option<i32> = Some(v1::ScheduledTaskRunStatus::Failed as i32);

fn base_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap()
}

async fn upsert_id(daemon: &AkortDaemon, req: v1::UpsertScheduledTaskRequest) -> String {
    upsert(daemon, req).await.result.unwrap().id
}

fn get_task(daemon: &AkortDaemon, id: &str) -> v1::ScheduledTask {
    daemon.read(|s| s.get::<v1::ScheduledTask>(id).cloned().unwrap())
}

async fn stored_tasks(daemon: &AkortDaemon) -> Vec<v1::ScheduledTask> {
    let bodies: Vec<Vec<u8>> = daemon
        .query_ledger(|c| {
            let mut stmt =
                c.prepare("SELECT body FROM entities WHERE kind = 'scheduled_tasks' ORDER BY id")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
        .unwrap();
    bodies
        .iter()
        .map(|body| prost::Message::decode(body.as_slice()).unwrap())
        .collect()
}

#[tokio::test]
async fn crud_upsert_partial_update_list_delete_and_stored_entity() {
    let t0 = base_time();
    let env = TestEnv::new("crud", t0, true).await;
    let (daemon, clock) = (&env.daemon, &env.clock);
    let mut req = create_req("  Nightly Check  ", "Run tests", interval(60_000));
    req.meta = Some(v1::CommandMeta {
        client_request_id: "req-create-1".to_owned(),
        ..Default::default()
    });
    req.max_iterations = Some(3);
    let created = upsert(daemon, req).await;
    let task_id = created.result.expect("ref").id;
    assert_eq!(created.revision, 1);

    let stored = stored_tasks(daemon).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].id, task_id);
    assert_eq!(stored[0].title, "Nightly Check");
    assert_eq!(
        (
            stored[0].enabled,
            stored[0].next_run_at_ms,
            stored[0].run_count
        ),
        (true, Some(t0.timestamp_millis() + 60_000), 0)
    );

    clock.advance(chrono::Duration::seconds(10));
    let upd = v1::UpsertScheduledTaskRequest {
        scheduled_task_id: Some(task_id.clone()),
        title: Some("Renamed Check".to_owned()),
        clear_max_iterations: true,
        ..Default::default()
    };
    assert_eq!(upsert(daemon, upd).await.revision, 2);
    let stored = stored_tasks(daemon).await;
    assert_eq!(
        (stored[0].title.as_str(), stored[0].revision),
        ("Renamed Check", 2)
    );

    let list_req = v1::ListScheduledTasksRequest {
        project_id: Some("proj-1".to_owned()),
        enabled_only: Some(true),
        ..Default::default()
    };
    let listed = daemon.read(|s| list_tasks(s, &list_req));
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].title, "Renamed Check");
    assert_eq!(listed[0].max_iterations, None);
    assert_eq!(
        listed[0].next_run_at_ms,
        Some(t0.timestamp_millis() + 60_000)
    );

    let del = v1::DeleteScheduledTaskRequest {
        scheduled_task_id: task_id.clone(),
        ..Default::default()
    };
    daemon
        .host(move |tx| decide_delete(tx, &del))
        .await
        .unwrap()
        .unwrap();
    assert!(daemon.read(|s| s.get::<v1::ScheduledTask>(&task_id).is_none()));
    assert!(stored_tasks(daemon).await.is_empty());
}

#[tokio::test]
async fn run_due_fires_bound_fresh_once_max_iter_and_no_offline_storm() {
    let t0 = base_time();
    let env = TestEnv::new("fire", t0, true).await;
    let (daemon, clock) = (&env.daemon, &env.clock);
    let (bound_mid, bound_root) = env.seed_mission(false).await;

    let mut req1 = create_req("Bound recurring", "Check status", interval(60_000));
    req1.bound_mission_id = Some(bound_mid.clone());
    req1.max_iterations = Some(2);
    let id1 = upsert_id(daemon, req1).await;
    let mut req2 = create_req(
        "One-shot fresh",
        "Run once",
        once(t0.timestamp_millis() + 120_000),
    );
    req2.fresh_session = Some(true);
    let id2 = upsert_id(daemon, req2).await;

    assert_eq!(
        earliest_next_run_ms(daemon),
        Some(t0.timestamp_millis() + 60_000)
    );
    assert_eq!(run_due(daemon, t0).await, 0);

    let t_off = t0 + chrono::Duration::minutes(10);
    clock.set(t_off);
    assert_eq!(run_due(daemon, t_off).await, 2);

    let task1 = get_task(daemon, &id1);
    assert_eq!((task1.run_count, task1.enabled), (1, true));
    assert_eq!(
        task1.next_run_at_ms,
        Some(t_off.timestamp_millis() + 60_000)
    );
    assert_eq!(
        task1.last_run_mission_id.as_deref(),
        Some(bound_mid.as_str())
    );
    assert_eq!(task1.last_run_status, SUCCEEDED);
    assert_eq!(
        daemon.read(|s| s
            .internal
            .agents
            .get(&bound_root)
            .map_or(0, |m| m.system_inbox.len())),
        1
    );

    let task2 = get_task(daemon, &id2);
    assert_eq!(
        (task2.run_count, task2.enabled, task2.next_run_at_ms),
        (1, false, None)
    );
    let fresh_mid = task2.last_run_mission_id.expect("created fresh mission");
    assert_ne!(fresh_mid, bound_mid);
    assert!(daemon.read(|s| s.get::<v1::Mission>(&fresh_mid).is_some()));
    assert_eq!(run_due(daemon, t_off).await, 0);

    let t_final = t_off + chrono::Duration::minutes(1);
    clock.set(t_final);
    assert_eq!(run_due(daemon, t_final).await, 1);
    let t1_final = get_task(daemon, &id1);
    assert_eq!(
        (
            t1_final.run_count,
            t1_final.enabled,
            t1_final.next_run_at_ms
        ),
        (2, false, None)
    );
    assert_eq!(earliest_next_run_ms(daemon), None);
}

#[tokio::test]
async fn run_now_keeps_future_schedule_and_failure_clears_last_run_mission_id() {
    let t0 = base_time();
    let env = TestEnv::new("run-now-and-fail", t0, true).await;
    let (daemon, clock) = (&env.daemon, &env.clock);
    let id = upsert_id(daemon, create_req("Hourly", "Ping", interval(3_600_000))).await;

    let run_req = v1::RunScheduledTaskNowRequest {
        scheduled_task_id: id.clone(),
        ..Default::default()
    };
    daemon
        .host(move |tx| decide_run_now(tx, &run_req))
        .await
        .unwrap()
        .unwrap();
    let after_now = get_task(daemon, &id);
    assert_eq!(after_now.run_count, 1);
    assert_eq!(
        after_now.next_run_at_ms,
        Some(t0.timestamp_millis() + 3_600_000)
    );
    assert_eq!(after_now.last_run_status, SUCCEEDED);
    assert!(after_now.last_run_mission_id.is_some());

    // Remove project so dispatch fails; schedule advances, records Failed, and clears stale mission id.
    daemon
        .host(|tx| {
            let _ = tx.remove::<v1::Project>("proj-1");
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let t1 = t0 + chrono::Duration::hours(1);
    clock.set(t1);
    assert_eq!(run_due(daemon, t1).await, 1);
    let after_fail = get_task(daemon, &id);
    assert_eq!(after_fail.run_count, 2);
    assert_eq!(
        after_fail.next_run_at_ms,
        Some(t1.timestamp_millis() + 3_600_000)
    );
    assert_eq!(after_fail.last_run_status, FAILED);
    assert_eq!(after_fail.last_run_mission_id, None);
    assert!(
        after_fail
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("project"))
    );
}

#[tokio::test]
async fn unroutable_project_fails_cleanly_without_orphan_mission_or_wake() {
    let t0 = base_time();
    let env = TestEnv::new("unroutable", t0, false).await;
    let (daemon, clock) = (&env.daemon, &env.clock);
    let id = upsert_id(daemon, create_req("No route", "Ping", interval(60_000))).await;

    let t1 = t0 + chrono::Duration::minutes(1);
    clock.set(t1);
    assert_eq!(run_due(daemon, t1).await, 1);

    let task = get_task(daemon, &id);
    assert_eq!(task.run_count, 1);
    assert_eq!(task.last_run_status, FAILED);
    assert_eq!(task.last_run_mission_id, None);
    assert_eq!(task.next_run_at_ms, Some(t1.timestamp_millis() + 60_000));
    assert!(
        task.last_error
            .as_deref()
            .is_some_and(|e| e.contains("route"))
    );
    assert_eq!(daemon.read(|s| s.rows::<v1::Mission>().len()), 0);
    assert_eq!(daemon.read(|s| s.rows::<v1::Agent>().len()), 0);
}

#[tokio::test]
async fn draining_run_due_claims_zero_tasks() {
    let t0 = base_time();
    let env = TestEnv::new("loop-drain", t0, true).await;
    let (daemon, clock) = (&env.daemon, &env.clock);
    let id = upsert_id(
        daemon,
        create_req("One-shot", "Hello", once(t0.timestamp_millis() + 60_000)),
    )
    .await;

    // Draining blocks direct run_due calls and leaves the due one-shot untouched.
    daemon.set_draining_for_update(true);
    let due = t0 + chrono::Duration::minutes(2);
    clock.set(due);
    assert_eq!(run_due(daemon, due).await, 0);
    let untouched = get_task(daemon, &id);
    assert_eq!(untouched.run_count, 0);
    assert!(untouched.enabled);
}

#[tokio::test]
async fn stop_rx_inside_writer_blocks_task_claim_without_firing() {
    let t0 = base_time();
    let env = TestEnv::new("stop-rx-writer", t0, true).await;
    let (daemon, clock) = (&env.daemon, &env.clock);
    let fire_at = t0.timestamp_millis() + 60_000;
    let id1 = upsert_id(daemon, create_req("Once 1", "p1", once(fire_at))).await;
    let id2 = upsert_id(daemon, create_req("Once 2", "p2", once(fire_at))).await;
    let due = t0 + chrono::Duration::minutes(2);
    clock.set(due);

    let (stop_tx, stop_rx) = watch::channel(false);
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let blocker_daemon = daemon.clone();
    let blocker = tokio::spawn(async move {
        crate::internal::store(&blocker_daemon)
            .run(move |_writer| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Ok::<(), crate::error::DaemonError>(())
            })
            .await
            .unwrap()
            .unwrap();
    });
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("writer entered")
        .expect("entered ok");

    let run_daemon = daemon.clone();
    let run_rx = stop_rx.clone();
    let runner = tokio::spawn(async move { run_due_with_stop(&run_daemon, due, &run_rx).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    stop_tx.send(true).unwrap();
    release_tx.send(()).unwrap();

    blocker.await.unwrap();
    let fired = tokio::time::timeout(Duration::from_secs(2), runner)
        .await
        .expect("run_due_with_stop finished")
        .expect("runner ok");
    assert_eq!(fired, 0);
    for id in [&id1, &id2] {
        let task = get_task(daemon, id);
        assert_eq!(task.run_count, 0);
        assert!(task.enabled);
    }
}

/// Real time that bounds every wait; it only ever elapses when a test is about to fail.
const LIMIT: Duration = Duration::from_secs(90);

const MINUTE: Duration = Duration::from_secs(60);

/// A daemon with a one-shot that is due a minute after it was stored.
async fn with_one_shot(name: &str) -> (TestEnv, String) {
    let t0 = base_time();
    let env = TestEnv::new(name, t0, true).await;
    let trigger = once(t0.timestamp_millis() + 60_000);
    let id = upsert_id(&env.daemon, create_req("One-shot", "Hello", trigger)).await;
    (env, id)
}

impl TestEnv {
    /// Makes the one-shot due; the daemon's clock wakes nobody.
    fn pass_a_minute(&self) {
        self.clock.set(base_time() + chrono::Duration::minutes(1));
    }

    fn runs(&self, id: &str) -> u32 {
        get_task(&self.daemon, id).run_count
    }

    /// Writes what this thread logs into a file of the daemon's folder while the guard lives.
    fn log(&self) -> tracing::subscriber::DefaultGuard {
        let file = std::fs::File::create(self.dir.join("test.log")).unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(Arc::new(file))
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        guard
    }

    /// Runs that the ledger refused since [`Self::log`].
    fn refused(&self) -> usize {
        let log = std::fs::read_to_string(self.dir.join("test.log")).unwrap();
        log.matches("scheduled task host tx failed").count()
    }

    async fn batch(&self, sql: &'static str) {
        let done = self.daemon.host(move |tx| {
            tx.sql().execute_batch(sql).unwrap();
            Ok(())
        });
        done.await.unwrap().unwrap();
    }

    /// Polls a loop until it waits; the writer answers in order, so each commit here follows what the loop asked of it.
    async fn until_idle(&self, mut running: Pin<&mut impl Future<Output = ()>>) {
        for _ in 0..3 {
            assert!(still_pending(running.as_mut()).await, "the loop ended");
            self.batch("").await;
        }
        assert!(still_pending(running).await, "the loop ended");
    }

    async fn until_fired(&self, running: Pin<&mut impl Future<Output = ()>>, id: &str) {
        let mut commits = crate::internal::commits(&self.daemon);
        let fired = async {
            while self.runs(id) == 0 {
                commits.recv().await.expect("a commit");
            }
        };
        tokio::time::timeout(LIMIT, async {
            tokio::select! {
                () = running => panic!("the loop ended"),
                () = fired => {}
            }
        })
        .await
        .expect("fired within the limit");
    }
}

/// An edit of a task that changes nothing about when it runs.
fn rename(id: &str) -> v1::UpsertScheduledTaskRequest {
    v1::UpsertScheduledTaskRequest {
        scheduled_task_id: Some(id.to_owned()),
        title: Some("Renamed".to_owned()),
        ..Default::default()
    }
}

const REFUSE: &str =
    "CREATE TRIGGER refuse BEFORE UPDATE ON entities WHEN NEW.kind = 'scheduled_tasks'
                      BEGIN SELECT RAISE(ABORT, 'full'); END";

#[tokio::test(start_paused = true)]
async fn work_committed_between_read_and_wait_runs() {
    let clock = StillClock::hold();
    let (env, id) = with_one_shot("wake-between").await;
    env.pass_a_minute();
    env.batch(REFUSE).await;
    let (_stop, stop_rx) = watch::channel(false);
    let mut running = pin!(run_scheduled_tasks_loop(env.daemon.clone(), stop_rx));

    // The loop's run, which fails, and then an edit queue up behind a held writer.
    let (release, held) = mpsc::channel::<()>();
    let store = crate::internal::store(&env.daemon);
    let mut holding = pin!(store.run(move |_| {
        let _ = held.recv();
    }));
    assert!(still_pending(holding.as_mut()).await);
    assert!(still_pending(running.as_mut()).await);
    let edit = rename(&id);
    let mut editing = pin!(env.daemon.host(move |tx| {
        tx.sql().execute_batch("DROP TRIGGER refuse").unwrap();
        decide_upsert(tx, &edit)
    }));
    assert!(still_pending(editing.as_mut()).await);
    drop(release);
    // The loop is not polled here, so the edit is stored before it can wait for its retry.
    holding.await.unwrap();
    editing.await.unwrap().unwrap();
    assert_eq!(env.runs(&id), 0);

    env.until_fired(running, &id).await;
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn rows_from_an_earlier_process_run_at_start_without_a_wake() {
    let clock = StillClock::hold();
    let (mut env, id) = with_one_shot("wake-restart").await;
    env.daemon.shutdown();
    env.pass_a_minute();
    env.daemon = open(&env.dir, &env.clock);
    let (_stop, stop_rx) = watch::channel(false);
    let running = pin!(run_scheduled_tasks_loop(env.daemon.clone(), stop_rx));
    env.until_fired(running, &id).await;
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_second_daemon_in_the_process_is_not_woken() {
    let clock = StillClock::hold();
    let (env, id) = with_one_shot("wake-one").await;
    let (other, other_id) = with_one_shot("wake-other").await;
    let (_stop, stop_rx) = watch::channel(false);
    let mut running = pin!(run_scheduled_tasks_loop(
        env.daemon.clone(),
        stop_rx.clone()
    ));
    let mut idle = pin!(run_scheduled_tasks_loop(other.daemon.clone(), stop_rx));
    env.until_idle(running.as_mut()).await;
    other.until_idle(idle.as_mut()).await;
    env.pass_a_minute();
    other.pass_a_minute();

    upsert(&env.daemon, rename(&id)).await;
    env.until_fired(running, &id).await;
    other.until_idle(idle.as_mut()).await;
    assert_eq!(other.runs(&other_id), 0, "another daemon's commit");
    upsert(&other.daemon, rename(&other_id)).await;
    other.until_fired(idle, &other_id).await;
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn the_end_of_a_drain_runs_a_due_task_with_no_time_passing() {
    let clock = StillClock::hold();
    let (env, id) = with_one_shot("wake-drain").await;
    env.daemon.set_draining_for_update(true);
    env.pass_a_minute();
    let (_stop, stop_rx) = watch::channel(false);
    let mut running = pin!(run_scheduled_tasks_loop(env.daemon.clone(), stop_rx));
    env.until_idle(running.as_mut()).await;
    assert_eq!(env.runs(&id), 0);

    env.daemon.set_draining_for_update(false);
    env.until_fired(running, &id).await;
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn shutdown_ends_the_schedule_loop_without_a_stop_signal() {
    let clock = StillClock::hold();
    let (env, _) = with_one_shot("wake-shutdown").await;
    let (_stop, stop_rx) = watch::channel(false);
    let mut running = pin!(run_scheduled_tasks_loop(env.daemon.clone(), stop_rx));
    env.until_idle(running.as_mut()).await;
    env.daemon.signal_shutdown();
    tokio::time::timeout(LIMIT, running)
        .await
        .expect("the loop ends");
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_task_runs_when_it_is_due_and_again_a_second_after_it_failed() {
    let clock = StillClock::hold();
    let (env, id) = with_one_shot("wake-timers").await;
    env.batch(REFUSE).await;
    let _log = env.log();
    let (_stop, stop_rx) = watch::channel(false);
    let mut running = pin!(run_scheduled_tasks_loop(env.daemon.clone(), stop_rx));
    env.until_idle(running.as_mut()).await;
    env.pass_a_minute();
    tokio::time::advance(MINUTE - Duration::from_millis(1)).await;
    env.until_idle(running.as_mut()).await;
    assert_eq!(env.refused(), 0, "it slept until the task was due");
    tokio::time::advance(Duration::from_millis(1)).await;
    env.until_idle(running.as_mut()).await;
    assert_eq!(env.refused(), 1, "the run at its due time was refused");
    env.batch("DROP TRIGGER refuse").await;
    tokio::time::advance(Duration::from_millis(999)).await;
    env.until_idle(running.as_mut()).await;
    assert_eq!((env.runs(&id), env.refused()), (0, 1), "its pause");
    tokio::time::advance(Duration::from_millis(1)).await;
    env.until_fired(running, &id).await;
    assert_eq!(clock.passed(), MINUTE + Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn an_automatic_run_wakes_the_schedule() {
    let clock = StillClock::hold();
    let env = TestEnv::new("wake-run", base_time(), true).await;
    let id = upsert_id(&env.daemon, create_req("Each", "Hello", interval(60_000))).await;
    env.pass_a_minute();
    let wake = env.daemon.wakes().on(&[SCHEDULE]);
    assert_eq!(run_due(&env.daemon, env.daemon.now()).await, 1);
    let task = get_task(&env.daemon, &id);
    assert_eq!((task.run_count, task.enabled), (1, true));
    let woken = tokio::time::timeout(Duration::ZERO, wake.notified()).await;
    assert!(woken.is_ok(), "its next run is a new one");
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn switching_an_exhausted_task_off_wakes_the_schedule() {
    let clock = StillClock::hold();
    let (env, id) = with_one_shot("wake-exhausted").await;
    env.pass_a_minute();
    let mut spent = get_task(&env.daemon, &id);
    spent.max_iterations = Some(0);
    let stored = env.daemon.host(move |tx| {
        tx.put(spent);
        Ok(())
    });
    stored.await.unwrap().unwrap();
    let wake = env.daemon.wakes().on(&[SCHEDULE]);

    assert_eq!(run_due(&env.daemon, env.daemon.now()).await, 0);
    let task = get_task(&env.daemon, &id);
    assert_eq!((task.enabled, task.next_run_at_ms), (false, None));
    let woken = tokio::time::timeout(Duration::ZERO, wake.notified()).await;
    assert!(woken.is_ok());
    assert_eq!(clock.passed(), Duration::ZERO);
}
