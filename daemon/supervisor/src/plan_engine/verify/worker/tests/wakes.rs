//! What wakes the worker, in paused time: with the clock held, only a commit can.

use std::pin::{Pin, pin};

use super::*;
use crate::test_support::{StillClock, still_pending};

async fn batch(daemon: &AkortDaemon, sql: &'static str) {
    let done = daemon.host(move |tx| {
        tx.sql.execute_batch(sql).expect("batch");
        Ok(())
    });
    done.await.expect("host").expect("accepted");
}

/// Polls a worker that runs nothing until it waits; the writer answers in order, so each commit here follows the worker's read.
async fn until_idle(daemon: &AkortDaemon, mut worker: Pin<&mut impl Future<Output = ()>>) {
    for _ in 0..3 {
        assert!(still_pending(worker.as_mut()).await, "the worker ended");
        batch(daemon, "").await;
    }
    assert!(still_pending(worker).await, "the worker ended");
}

/// Runs the worker until the lane's attempt is settled.
async fn until_settled(daemon: &AkortDaemon, worker: Pin<&mut impl Future<Output = ()>>) {
    let mut commits = crate::internal::commits(daemon);
    let settled = async {
        while attestation(daemon).passed.is_none() {
            commits.recv().await.expect("a commit");
        }
    };
    within(async {
        tokio::select! {
            () = worker => panic!("the worker ended"),
            () = settled => {}
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_requeued_verify_claim_runs_without_a_tick() {
    let clock = StillClock::hold();
    let root = TempDir::new("wake-requeue");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let config = config(&root.0);
    let attempt = verify(&daemon, &base, &head).await;
    let claimed = daemon.host(claim_next).await.expect("host");
    claimed.expect("claim").expect("pending");
    in_flight().remove(&attempt);
    let mut worker = pin!(run(daemon.clone(), config.clone()));
    until_idle(&daemon, worker.as_mut()).await;
    assert_eq!(outbox_state(&daemon, &attempt).await, "claimed");

    sweep_orphans(&daemon, &config, daemon.now())
        .await
        .expect("sweep");
    assert_eq!(outbox_state(&daemon, &attempt).await, "pending");
    until_settled(&daemon, worker).await;
    let settled = attestation(&daemon);
    assert_eq!((settled.passed, settled.claim_generation), (Some(true), 2));
    assert_eq!(clock.passed(), Duration::ZERO);
    daemon.shutdown();
}

#[tokio::test(start_paused = true)]
async fn after_an_error_the_worker_tries_again_in_5_s() {
    let clock = StillClock::hold();
    let root = TempDir::new("wake-error");
    let (repo, base, head) = rename_repo(&root.0);
    let daemon = verify_daemon(&root.0, &repo, None).await;
    let attempt = verify(&daemon, &base, &head).await;
    batch(
        &daemon,
        "CREATE TRIGGER refuse BEFORE UPDATE ON outbox BEGIN SELECT RAISE(ABORT, 'full'); END",
    )
    .await;
    let mut worker = pin!(run(daemon.clone(), config(&root.0)));
    until_idle(&daemon, worker.as_mut()).await;
    batch(&daemon, "DROP TRIGGER refuse").await;

    let almost = Duration::from_millis(4_999);
    for wait in [Duration::ZERO, almost] {
        tokio::time::advance(wait).await;
        until_idle(&daemon, worker.as_mut()).await;
        assert_eq!(outbox_state(&daemon, &attempt).await, "pending");
    }
    tokio::time::advance(Duration::from_millis(1)).await;
    until_settled(&daemon, worker).await;
    assert_eq!(attestation(&daemon).passed, Some(true));
    assert_eq!(clock.passed(), Duration::from_secs(5));
    daemon.shutdown();
}
