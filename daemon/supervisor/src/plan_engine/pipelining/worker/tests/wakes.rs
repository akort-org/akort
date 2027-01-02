//! What wakes the worker and its waiters, in paused time: with the clock held, only a commit can.

use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::task::{Context, Wake, Waker};

use super::*;
use crate::test_support::{StillClock, still_pending};

/// Runs `work` beside the worker.
async fn drive<T>(worker: Pin<&mut impl Future<Output = ()>>, work: impl Future<Output = T>) -> T {
    within(async {
        tokio::select! {
            () = worker => panic!("the worker ended"),
            done = work => done,
        }
    })
    .await
}

/// Polls a worker that runs nothing until it waits; the writer answers in order, so each commit here follows the worker's read.
async fn until_idle(lane: &Lane, mut worker: Pin<&mut impl Future<Output = ()>>) {
    for _ in 0..3 {
        assert!(still_pending(worker.as_mut()).await, "the worker ended");
        lane.tx(|_| Ok(())).await;
    }
    assert!(still_pending(worker).await, "the worker ended");
}

async fn finished(lane: &Lane, key: &str) {
    assert!(wait_intent(&lane.daemon, key, LIMIT).await.expect("wait"));
}

/// Lets a new worker finish a first intent, and with it its one git check, and then wait.
async fn warm_up(lane: &Lane, mut worker: Pin<&mut impl Future<Output = ()>>) {
    let first = lane.ask(None).await;
    drive(worker.as_mut(), finished(lane, &first)).await;
    until_idle(lane, worker).await;
}

/// Runs `work` once every waiter has read its row and waits for a wake; fails if a waiter returns by its deadline instead.
pub(super) async fn beside_waiting<W, T>(
    clock: StillClock,
    waiters: impl Future<Output = W>,
    work: impl Future<Output = T>,
) -> (W, T) {
    // The free clock moves only when every task waits and no read runs, so this sleep outlasts the first reads.
    drop(clock);
    let working = async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let clock = StillClock::hold();
        let start = tokio::time::Instant::now();
        let done = work.await;
        drop(clock);
        (done, start)
    };
    let (waited, (done, start)) = tokio::join!(biased; waiters, working);
    assert_eq!(start.elapsed(), Duration::ZERO, "a waiter was not woken");
    (waited, done)
}

async fn batch(lane: &Lane, sql: &'static str) {
    lane.tx(move |tx| {
        tx.sql().execute_batch(sql).expect("batch");
        Ok(())
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_intent_committed_between_read_and_wait_runs_without_a_tick() {
    let clock = StillClock::hold();
    let lane = Lane::disjoint().await;
    let mut worker = pin!(run(lane.daemon.clone()));
    warm_up(&lane, worker.as_mut()).await;

    // The woken worker's read and then the intent queue up behind a held writer.
    lane.tx(|tx| {
        tx.wake(RECONCILE_KIND);
        Ok(())
    })
    .await;
    let (release, held) = mpsc::channel::<()>();
    let mut holding = pin!(lane.tx(move |_| {
        let _ = held.recv();
        Ok(())
    }));
    assert!(still_pending(holding.as_mut()).await);
    assert!(still_pending(worker.as_mut()).await);
    let mut asking = pin!(lane.ask(None));
    assert!(still_pending(asking.as_mut()).await);
    drop(release);
    // The worker is not polled here, so the intent is stored before it can wait.
    holding.await;
    let key = asking.await;
    assert_eq!(lane.row(&key).await, ("pending".to_owned(), 0));

    drive(worker, finished(&lane, &key)).await;
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn pending_rows_of_an_earlier_process_run_at_start() {
    let clock = StillClock::hold();
    let mut lane = Lane::disjoint().await;
    let keys = [lane.ask(None).await, lane.ask(None).await];
    lane.restart();
    let mut worker = pin!(run(lane.daemon.clone()));
    for key in &keys {
        drive(worker.as_mut(), finished(&lane, key)).await;
    }
    lane.assert_merged_once();
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[derive(Default)]
struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn a_second_daemon_is_not_woken() {
    let clock = StillClock::hold();
    let (lane, other) = (Lane::disjoint().await, Lane::disjoint().await);
    let mut worker = pin!(run(lane.daemon.clone()));
    let mut idle = pin!(run(other.daemon.clone()));
    warm_up(&lane, worker.as_mut()).await;
    warm_up(&other, idle.as_mut()).await;
    let woken = Arc::new(Woken::default());
    let waker = Waker::from(woken.clone());
    let polled = idle.as_mut().poll(&mut Context::from_waker(&waker));
    assert!(polled.is_pending());

    let key = lane.ask(None).await;
    drive(worker, finished(&lane, &key)).await;
    assert!(!woken.0.load(Ordering::SeqCst), "another daemon's commit");
    other.ask(None).await;
    assert!(woken.0.load(Ordering::SeqCst), "its own commit");
    assert_eq!(clock.passed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_committed_move_wakes_its_waiter_at_once() {
    let clock = StillClock::hold();
    let lane = Lane::disjoint().await;
    let (key, claim, git, record) = planned(&lane).await;
    // No worker and no `run_one`: nothing but the commit that closes the move can tell the waiter.
    let moving = moves::run(&lane.daemon, &claim, &git, record, StopAt::Settled);
    let (_, moved) = beside_waiting(clock, finished(&lane, &key), moving).await;
    moved.expect("moved");
    lane.assert_merged_once();
}

#[tokio::test(start_paused = true)]
async fn two_waiters_of_one_intent_both_return() {
    let clock = StillClock::hold();
    let lane = Lane::disjoint().await;
    let (key, claim, git, record) = planned(&lane).await;
    let moving = moves::run(&lane.daemon, &claim, &git, record, StopAt::Settled);
    let both = async { tokio::join!(finished(&lane, &key), finished(&lane, &key)) };
    beside_waiting(clock, both, moving).await.1.expect("moved");
}

#[tokio::test(start_paused = true)]
async fn a_given_up_intent_wakes_its_waiter() {
    let clock = StillClock::hold();
    let lane = Lane::disjoint().await;
    let key = lane.ask(None).await;
    for _ in 1..claim::MAX_CLAIMS {
        let claim = claimed(&lane).await;
        release(&lane.daemon, &claim, "again").await.expect("again");
    }
    let last = claimed(&lane).await;
    let giving_up = release(&lane.daemon, &last, "for the last time");
    let (_, given_up) = beside_waiting(clock, finished(&lane, &key), giving_up).await;
    given_up.expect("given up");
    assert_eq!(lane.refusal().reason, ReconcileReason::GitFailed);
}

#[tokio::test(start_paused = true)]
async fn after_an_error_the_worker_tries_again_in_5_s() {
    let clock = StillClock::hold();
    let lane = Lane::disjoint().await;
    let mut worker = pin!(run(lane.daemon.clone()));
    warm_up(&lane, worker.as_mut()).await;
    batch(
        &lane,
        "CREATE TRIGGER refuse BEFORE UPDATE ON outbox BEGIN SELECT RAISE(ABORT, 'full'); END",
    )
    .await;
    let key = lane.ask(None).await;
    until_idle(&lane, worker.as_mut()).await;
    batch(&lane, "DROP TRIGGER refuse").await;

    let almost = Duration::from_millis(4_999);
    for wait in [Duration::ZERO, almost] {
        tokio::time::advance(wait).await;
        until_idle(&lane, worker.as_mut()).await;
        assert_eq!(lane.row(&key).await, ("pending".to_owned(), 0));
    }
    tokio::time::advance(Duration::from_millis(1)).await;
    drive(worker, finished(&lane, &key)).await;
    assert_eq!(clock.passed(), Duration::from_secs(5));
}
