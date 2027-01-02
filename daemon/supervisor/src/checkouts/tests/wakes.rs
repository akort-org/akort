//! What wakes the worker, in paused time: with the clock held, only a wake that was raised can.

use std::pin::{Pin, pin};
use std::sync::mpsc;

use akort_daemon_mission::mission::checkout::{CHECKOUT, ClaimGate, ask_again, claim_gate};
use akort_daemon_mission::mission::checkout_policy::Assignment;
use akort_daemon_mission::mission::completion::Cause;
use tokio::sync::Notify;

use super::*;
use crate::maintenance::{MIN_MAINTENANCE_INTERVAL, spawn_maintenance};
use crate::plan_engine::verify::VerifyConfig;
use crate::test_support::{StillClock, still_pending};

/// An agent and its worktree, requested in one transaction as a spawn does it.
async fn spawned(rig: &Rig, id: &'static str) {
    rig.tx(move |tx| {
        let assigned = Assignment::Own {
            origin: CheckoutOrigin::ProjectHead,
        };
        put_agent(tx, id, AgentState::Waiting);
        let (checkout, checkout_from) = assigned.stored();
        let meta = AgentMeta {
            mission_id: MISSION.to_owned(),
            turn_settled: true,
            checkout,
            checkout_from,
            ..Default::default()
        };
        tx.internal().agents.insert(id.to_owned(), meta);
        assigned.request(tx);
        Ok(())
    })
    .await;
}

/// An agent whose worktree is in `state`, stored without a wake.
async fn stored(rig: &Rig, id: &'static str, state: CheckoutState) {
    let checkout = AgentCheckout {
        state,
        tip_sha: (state == CheckoutState::Removing).then(|| "tip".to_owned()),
        ..Default::default()
    };
    rig.agent_with(id, checkout).await;
}

/// Polls a worker that runs no git until it waits; the writer answers in order, so each commit here follows the worker's read.
async fn until_idle(rig: &Rig, mut worker: Pin<&mut impl Future<Output = ()>>) {
    for _ in 0..3 {
        assert!(still_pending(worker.as_mut()).await, "the worker ended");
        rig.tx(|_| Ok(())).await;
    }
    assert!(still_pending(worker).await, "the worker ended");
}

/// Runs the worker until the worktree of `id` is in `state`, which a wake of the same commit has to tell.
async fn reaches(
    rig: &Rig,
    worker: Pin<&mut impl Future<Output = ()>>,
    id: &str,
    state: CheckoutState,
) {
    let wake = rig.daemon.wakes().on(&[CHECKOUT]);
    let reached = async {
        while rig.checkout(id).state != state {
            wake.notified().await;
        }
    };
    within(async {
        tokio::select! {
            () = worker => panic!("the worker ended"),
            () = reached => {}
        }
    })
    .await;
}

async fn wake(rig: &Rig) {
    rig.tx(|tx| {
        tx.wake(CHECKOUT);
        Ok(())
    })
    .await;
}

/// Takes the stored permit, if there is one.
async fn woke(permit: &Notify) -> bool {
    tokio::time::timeout(Duration::ZERO, permit.notified())
        .await
        .is_ok()
}

#[tokio::test(start_paused = true)]
async fn work_committed_between_read_and_wait_runs() {
    let clock = StillClock::hold();
    let rig = Rig::new().await;
    let mut worker = pin!(run(rig.daemon.clone()));
    until_idle(&rig, worker.as_mut()).await;

    // The woken worker's read and then the request queue up behind a held writer.
    wake(&rig).await;
    let (release, held) = mpsc::channel::<()>();
    let mut holding = pin!(rig.tx(move |_| {
        let _ = held.recv();
        Ok(())
    }));
    assert!(still_pending(holding.as_mut()).await);
    assert!(still_pending(worker.as_mut()).await);
    let mut asking = pin!(spawned(&rig, A));
    assert!(still_pending(asking.as_mut()).await);
    drop(release);
    // The worker is not polled here, so the request is stored before it can wait.
    holding.await;
    asking.await;
    rig.assert_state(A, CheckoutState::Provisioning);

    reaches(&rig, worker, A, CheckoutState::Ready).await;
    rig.assert_ready(A);
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn rows_from_an_earlier_process_run_at_start_without_a_wake() {
    let clock = StillClock::hold();
    let mut rig = Rig::new().await;
    rig.agent(A, CheckoutOrigin::ProjectHead).await;
    rig.restart();
    let worker = pin!(run(rig.daemon.clone()));
    reaches(&rig, worker, A, CheckoutState::Ready).await;
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_second_daemon_in_the_process_is_not_woken() {
    let clock = StillClock::hold();
    let (rig, other) = (Rig::new().await, Rig::new().await);
    let mut worker = pin!(run(rig.daemon.clone()));
    let mut idle = pin!(run(other.daemon.clone()));
    until_idle(&rig, worker.as_mut()).await;
    until_idle(&other, idle.as_mut()).await;
    stored(&other, B, CheckoutState::Removed).await;

    spawned(&rig, A).await;
    reaches(&rig, worker, A, CheckoutState::Ready).await;
    until_idle(&other, idle.as_mut()).await;
    // The first read of any pass would have taken it back to `Provisioning`.
    other.assert_state(B, CheckoutState::Removed);

    wake(&other).await;
    reaches(&other, idle, B, CheckoutState::Ready).await;
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_child_waiting_for_a_folder_starts_when_it_is_ready_and_when_it_failed() {
    let clock = StillClock::hold();
    let mut ends = 0;
    for end in [CheckoutState::Ready, CheckoutState::Failed] {
        let rig = Rig::new().await;
        if end == CheckoutState::Failed {
            let trees = rig.repo.dir().join("state-worktrees").join(PROJECT);
            let foreign = trees.join(PARENT);
            std::fs::create_dir_all(&foreign).expect("create dir");
            std::fs::write(foreign.join("theirs.txt"), "theirs\n").expect("write");
        }
        rig.agent(PARENT, CheckoutOrigin::ProjectHead).await;
        rig.agent(A, CheckoutOrigin::Agent(PARENT.to_owned())).await;
        // The child is first in the one pass at start, so it waits; only its parent's end can start it.
        let mut worker = pin!(run(rig.daemon.clone()));
        reaches(&rig, worker.as_mut(), PARENT, end).await;
        reaches(&rig, worker, A, end).await;
        ends += 1;
    }
    assert_eq!(clock.passed(), Duration::ZERO);
    assert_eq!(ends, 2);
    println!("variants: {ends}");
}

#[tokio::test(start_paused = true)]
async fn a_removal_wakes_however_it_ends() {
    let clock = StillClock::hold();
    let mut ends = 0;
    let rig = Rig::new().await;
    let permit = rig.daemon.wakes().on(&[CHECKOUT]);
    for (agent, end) in [
        (AgentState::Waiting, CheckoutState::Provisioning),
        (AgentState::Done, CheckoutState::Removed),
    ] {
        stored(&rig, A, CheckoutState::Removing).await;
        rig.set_state(A, agent).await;
        assert!(!woke(&permit).await);
        assert!(rig.tx(|tx| ledger::removed(tx, A, 0)).await);
        rig.assert_state(A, end);
        assert!(woke(&permit).await, "{end:?}");
        ends += 1;
    }

    stored(&rig, A, CheckoutState::Removing).await;
    assert!(rig.tx(|tx| ledger::keep(tx, A, 0, "dirty")).await);
    rig.assert_state(A, CheckoutState::Ready);
    assert!(woke(&permit).await, "a child may wait for this folder");
    ends += 1;
    assert!(rig.tx(|tx| ledger::keep(tx, A, 1, "unmerged")).await);
    assert!(!woke(&permit).await, "it was ready before");
    assert_eq!(clock.passed(), Duration::ZERO);
    assert_eq!(ends, 3);
    println!("variants: {ends}");
}

#[tokio::test(start_paused = true)]
async fn a_claim_on_a_removed_worktree_wakes_without_a_row() {
    let clock = StillClock::hold();
    let rig = Rig::new().await;
    let mut worker = pin!(run(rig.daemon.clone()));
    until_idle(&rig, worker.as_mut()).await;
    stored(&rig, A, CheckoutState::Removed).await;
    until_idle(&rig, worker.as_mut()).await;
    let before = rig.checkout(A);
    assert_eq!(before.state, CheckoutState::Removed, "nothing woke it yet");

    let gate = rig.tx(|tx| claim_gate(tx, A)).await;
    assert_eq!(gate, ClaimGate::Blocked);
    assert_eq!(rig.checkout(A), before, "the claim changed nothing");
    reaches(&rig, worker, A, CheckoutState::Ready).await;
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_message_for_a_failed_or_removed_worktree_wakes() {
    let clock = StillClock::hold();
    let mut asked = 0;
    for gone in [CheckoutState::Failed, CheckoutState::Removed] {
        let rig = Rig::new().await;
        let mut worker = pin!(run(rig.daemon.clone()));
        until_idle(&rig, worker.as_mut()).await;
        stored(&rig, A, gone).await;
        until_idle(&rig, worker.as_mut()).await;
        rig.assert_state(A, gone);

        rig.tx(|tx| {
            ask_again(tx, A, Cause::Message);
            Ok(())
        })
        .await;
        reaches(&rig, worker, A, CheckoutState::Ready).await;
        asked += 1;
    }
    assert_eq!(clock.passed(), Duration::ZERO);
    assert_eq!(asked, 2);
    println!("variants: {asked}");
}

/// Writes what this thread logs into `file` while the guard lives.
fn log_to(file: &Path) -> tracing::subscriber::DefaultGuard {
    let file = std::fs::File::create(file).expect("create log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(file))
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();
    guard
}

#[tokio::test(start_paused = true)]
async fn every_maintenance_tick_wakes_for_what_an_earlier_pass_left() {
    let clock = StillClock::hold();
    let rig = Rig::new().await;
    removal::merged(&rig, A).await;
    removal::reserve(&rig, A).await.expect("reserved");
    // Git deletes no branch whose lock someone else holds.
    let heads = rig.repo.main().join(".git/refs/heads");
    let lock = heads.join(format!("{}.lock", branch_of(A)));
    std::fs::create_dir_all(lock.parent().expect("parent")).expect("create dir");
    std::fs::write(&lock, "").expect("lock the branch");

    let log = rig.repo.dir().join("test.log");
    let _log = log_to(&log);
    let failures = || {
        let log = std::fs::read_to_string(&log).expect("read log");
        log.matches("worktree_removal_incomplete").count()
    };
    let verify = VerifyConfig::default();
    let task = spawn_maintenance(rig.daemon.clone(), verify, MIN_MAINTENANCE_INTERVAL);
    for passes in 1..=3 {
        within(async {
            while failures() < passes {
                rig.tx(|_| Ok(())).await;
            }
        })
        .await;
        // Long enough for another pass to show, if anything but a tick woke the worker.
        for _ in 0..8 {
            rig.tx(|_| Ok(())).await;
        }
        assert_eq!(failures(), passes);
        rig.assert_state(A, CheckoutState::Removing);
        if passes == 3 {
            std::fs::remove_file(&lock).expect("unlock the branch");
        }
        tokio::time::advance(MIN_MAINTENANCE_INTERVAL).await;
    }
    within(async {
        while rig.checkout(A).state != CheckoutState::Removed {
            rig.tx(|_| Ok(())).await;
        }
    })
    .await;
    assert_eq!(rig.branch(&branch_of(A)), None);
    assert_eq!(clock.passed(), 3 * MIN_MAINTENANCE_INTERVAL);
    rig.daemon.signal_shutdown();
    within(task).await.expect("maintenance exits");
}
