//! What every maintenance tick and boot do besides worktrees, and that no failing step stops another.

use std::pin::pin;
use std::sync::mpsc;

use akort_daemon_mission::mission::checkout::CHECKOUT;

use super::*;
use crate::maintenance::{MIN_MAINTENANCE_INTERVAL, boot_pass, run_maintenance, spawn_maintenance};
use crate::plan_engine::verify::VerifyConfig;
use crate::state::TurnEnd;
use crate::test_support::{StillClock, still_pending};

/// A child that no event completed, and a waiter whose holder no longer exists.
async fn seed_leftovers(rig: &Rig) {
    rig.tx(|tx| {
        put_agent(tx, PARENT, AgentState::Waiting);
        put_agent(tx, A, AgentState::Waiting);
        let mut child = tx.get::<v1::Agent>(A).cloned().expect("child");
        child.parent_id = Some(PARENT.to_owned());
        tx.put(child);
        for id in [PARENT, A] {
            let meta = AgentMeta {
                mission_id: MISSION.to_owned(),
                turn_id: format!("turn-{id}"),
                turn_generation: 1,
                turn_settled: true,
                last_turn_end: (id == A).then(|| TurnEnd {
                    turn_id: format!("turn-{id}"),
                    turn_generation: 1,
                    completed: true,
                    reason: None,
                }),
                ..Default::default()
            };
            tx.internal().agents.insert(id.to_owned(), meta);
        }
        tx.put(v1::Waiter {
            r#ref: Some(tx.make_ref("waiters", "w-gone", 1)),
            environment_id: tx.env.to_owned(),
            resource_key: "gpu".to_owned(),
            slots: 1,
            holder_id: "gone".to_owned(),
            position: 1,
            ..Default::default()
        });
        Ok(())
    })
    .await;
}

async fn drop_table(rig: &Rig, table: &'static str) {
    rig.tx(move |tx| {
        let sql = format!("DROP TABLE {table}");
        tx.sql().execute_batch(&sql).expect("drop table");
        Ok(())
    })
    .await;
}

async fn tick(rig: &Rig) -> Result<(), Status> {
    let now = rig.daemon.now();
    within(run_maintenance(&rig.daemon, &VerifyConfig::default(), now)).await
}

impl Rig {
    fn child_done(&self) -> bool {
        let state = self
            .daemon
            .read(|state| state.get::<v1::Agent>(A).and_then(|agent| agent.state));
        state == Some(AgentState::Done as i32)
    }

    fn waiters(&self) -> usize {
        self.daemon.read(|state| state.rows::<v1::Waiter>().len())
    }
}

#[tokio::test]
async fn a_tick_completes_missed_children_and_ends_dead_waiters() {
    let rig = Rig::new().await;
    seed_leftovers(&rig).await;
    tick(&rig).await.expect("tick");
    assert!(rig.child_done());
    assert_eq!(rig.waiters(), 0);
}

#[tokio::test]
async fn a_later_step_that_fails_does_not_stop_them() {
    let rig = Rig::new().await;
    seed_leftovers(&rig).await;
    drop_table(&rig, "staged_chunks").await;
    tick(&rig).await.expect_err("the staged GC has no table");
    assert!(rig.child_done());
    assert_eq!(rig.waiters(), 0);
}

#[tokio::test]
async fn a_failing_lease_sweep_stops_nothing_else() {
    let rig = Rig::new().await;
    seed_leftovers(&rig).await;
    drop_table(&rig, "dispatch_worktrees").await;
    // Later steps may miss the table too; only the next step matters here.
    let _ = tick(&rig).await;
    assert_eq!(rig.waiters(), 1, "the sweep really failed");
    assert!(rig.child_done());
}

#[tokio::test]
async fn boot_ends_dead_waiters() {
    let rig = Rig::new().await;
    seed_leftovers(&rig).await;
    let booted = within(boot_pass(&rig.daemon, &VerifyConfig::default())).await;
    booted.expect("boot pass");
    assert_eq!(rig.waiters(), 0);
}

#[tokio::test]
async fn the_maintenance_task_creates_at_boot_sweeps_on_a_tick_and_stops() {
    let rig = Rig::new().await;
    rig.agent(A, CheckoutOrigin::ProjectHead).await;
    let task = spawn_maintenance(
        rig.daemon.clone(),
        VerifyConfig::default(),
        MIN_MAINTENANCE_INTERVAL,
    );
    let reaches = async |state: CheckoutState| {
        within(async {
            while rig.checkout(A).state != state {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    };
    reaches(CheckoutState::Ready).await;
    rig.set_state(A, AgentState::Done).await;
    reaches(CheckoutState::Removed).await;
    rig.daemon.signal_shutdown();
    within(task).await.expect("maintenance exits");
}

#[tokio::test(start_paused = true)]
async fn a_pass_that_a_shutdown_cuts_off_wakes_nobody() {
    let _clock = StillClock::hold();
    let rig = Rig::new().await;
    seed_leftovers(&rig).await;
    let permit = rig.daemon.wakes().on(&[CHECKOUT]);
    let verify = VerifyConfig::default();
    let task = spawn_maintenance(rig.daemon.clone(), verify, MIN_MAINTENANCE_INTERVAL);
    // Lets the task start its ticker before time moves.
    tokio::task::yield_now().await;

    let (release, held) = mpsc::channel::<()>();
    let store = crate::internal::store(&rig.daemon);
    let mut holding = pin!(store.run(move |_| {
        let _ = held.recv();
    }));
    assert!(still_pending(holding.as_mut()).await);
    tokio::time::advance(MIN_MAINTENANCE_INTERVAL).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(rig.waiters(), 1, "the pass waits for the writer");
    rig.daemon.signal_shutdown();
    drop(release);
    holding.await.expect("released");
    within(task).await.expect("maintenance exits");
    assert_eq!(rig.waiters(), 0, "the pass had begun");
    let woken = tokio::time::timeout(Duration::ZERO, permit.notified()).await;
    assert!(woken.is_err(), "the worker stops too");
}
