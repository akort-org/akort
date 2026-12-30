//! Intents that cannot run, the background worker, and `wait_intent`.

use super::*;
use crate::state::DaemonState;

/// Every intent that is not done yet.
async fn unfinished(lane: &Lane) -> i64 {
    let query = "SELECT COUNT(*) FROM outbox WHERE kind = 'plan_reconcile' AND state != 'done'";
    let read = move |sql: &rusqlite::Connection| Ok(sql.query_row(query, [], |row| row.get(0))?);
    lane.daemon.query_ledger(read).await.expect("count")
}

#[tokio::test]
async fn an_intent_without_work_is_retired_and_the_next_one_runs() {
    let lane = Lane::disjoint().await;
    let asked = lane
        .tx(|tx| {
            node(tx, "no-deps")?;
            for gone in ["unknown", "no-deps", P] {
                hooks::enqueue(tx, gone, None);
            }
            Ok(hooks::enqueue(tx, N, None))
        })
        .await;
    assert_eq!(lane.run(StopAt::Settled).await, Some(asked));
    assert_eq!(unfinished(&lane).await, 0);
    lane.assert_merged_once();
}

#[tokio::test]
async fn a_done_or_archived_lane_is_left_alone() {
    for archived in [false, true] {
        let lane = Lane::disjoint().await;
        lane.tx(move |tx| {
            if archived {
                let mission = tx.get::<v1::Mission>(MISSION).cloned();
                let mut mission = mission.expect("mission");
                mission.archived = true;
                tx.put(mission);
            } else {
                tx.internal().nodes.modify(N, |meta| meta.done = true);
            }
            Ok(())
        })
        .await;
        lane.ask(None).await;
        assert_eq!(lane.run(StopAt::Settled).await, None);
        assert_eq!(unfinished(&lane).await, 0);
        lane.assert_untouched();
    }
}

#[tokio::test]
async fn a_lane_with_a_corrupt_pr_order_is_retired_and_left_alone() {
    let lane = Lane::disjoint().await;
    lane.tx(|tx| {
        for id in ["pr-1", "pr-2"] {
            tx.put(v1::PullRequest {
                r#ref: Some(tx.make_ref("prs", id, 1)),
                lane_id: N.to_owned(),
                ..Default::default()
            });
        }
        Ok(())
    })
    .await;
    lane.ask(None).await;
    assert_eq!(lane.run(StopAt::Settled).await, None);
    assert_eq!(unfinished(&lane).await, 0);
    lane.assert_untouched();
}

#[tokio::test]
async fn retiring_the_last_row_wakes_its_waiter() {
    let lane = Lane::disjoint().await;
    let key = lane.ask(None).await;
    lane.tx(|tx| {
        tx.internal().nodes.modify(N, |meta| meta.done = true);
        Ok(())
    })
    .await;
    let retire = async {
        // Lets the waiter subscribe first; it reads the row once and then only wakes on a notice.
        tokio::time::sleep(Duration::from_millis(500)).await;
        lane.run(StopAt::Settled).await
    };
    let both = async { tokio::join!(wait_intent(&lane.daemon, &key, LIMIT), retire) };
    let soon = tokio::time::timeout(LIMIT / 3, both).await;
    let (waited, ran) = soon.expect("the waiter is told, not timed out");
    assert!(waited.expect("wait"));
    assert_eq!(ran, None);
}

#[tokio::test]
async fn an_undecodable_intent_runs_as_a_background_trigger() {
    let lane = Lane::disjoint().await;
    let key = lane.ask(None).await;
    lane.tx(move |tx| {
        let spoil =
            "UPDATE outbox SET payload = 'text', claim_generation = 'x' WHERE intent_key = ?1";
        assert_eq!(tx.sql().execute(spoil, [key]).expect("spoil"), 1);
        Ok(())
    })
    .await;
    lane.drain().await;
    lane.assert_merged_once();
}

#[tokio::test]
async fn a_row_that_kills_every_run_is_given_up() {
    let mut lane = Lane::disjoint().await;
    let key = lane.ask(None).await;
    for _ in 0..claim::MAX_CLAIMS {
        assert!(lane.tx(claim::next).await.is_some());
        lane.recover().await;
    }
    lane.restart();
    assert_eq!(lane.run(StopAt::Settled).await, None);
    assert_eq!(lane.row(&key).await, ("done".to_owned(), 8));
    assert_eq!(lane.refusal().reason, ReconcileReason::GitFailed);
}

#[tokio::test]
async fn a_project_without_a_repository_is_refused() {
    let lane = Lane::disjoint().await;
    lane.tx(|tx| {
        let unbind = "DELETE FROM project_repo_bindings";
        assert_eq!(tx.sql().execute(unbind, []).expect("unbind"), 1);
        Ok(())
    })
    .await;
    lane.ask(None).await;
    lane.drain().await;
    assert_eq!(lane.refusal().reason, ReconcileReason::WorktreeUnresolved);
}

#[tokio::test]
async fn a_dropped_caller_strands_nothing_and_the_worker_finishes_at_boot() {
    let mut lane = Lane::disjoint().await;
    let key = lane.ask(None).await;
    let waited = wait_intent(&lane.daemon, &key, Duration::ZERO).await;
    assert!(!waited.expect("wait"));
    assert_eq!(lane.row(&key).await, ("pending".to_owned(), 0));
    let unknown = wait_intent(&lane.daemon, "reconcile:n:none", LIMIT).await;
    assert_eq!(unknown.expect_err("no row").code(), tonic::Code::NotFound);

    lane.restart();
    lane.recover().await;
    let worker = spawn_reconcile_worker(lane.daemon.clone());
    assert!(wait_intent(&lane.daemon, &key, LIMIT).await.expect("wait"));
    lane.assert_merged_once();
    // The idle worker is woken by the next intent.
    let key = lane.ask(None).await;
    assert!(wait_intent(&lane.daemon, &key, LIMIT).await.expect("wait"));
    lane.daemon.shutdown();
    within(worker).await.expect("the worker ends cleanly");
}

#[tokio::test]
async fn a_shutdown_during_planning_leaves_the_claim_for_recovery() {
    let mut lane = Lane::disjoint().await;
    let key = lane.ask(None).await;
    let claim = lane.tx(claim::next).await.expect("claimed");
    lane.daemon.shutdown();
    let draft = within(plan::draft(&lane.daemon, &claim.seen.facts)).await;
    assert_eq!(
        draft.err().map(|status| status.code()),
        Some(tonic::Code::Unavailable)
    );
    lane.restart();
    lane.recover().await;
    assert_eq!(lane.row(&key).await.0, "pending");
    lane.drain().await;
    lane.assert_merged_once();
}

#[tokio::test]
async fn a_daemon_without_pipelining_state_writes_nothing_and_stops() {
    let repo = Repo::new();
    let daemon = open(&repo);
    let head = crate::internal::cut(&daemon).head;
    within(recover(&daemon)).await.expect("recover");
    let idle = within(run_one(&daemon, StopAt::Settled)).await;
    assert_eq!(idle.expect("run"), None);
    assert_eq!(crate::internal::cut(&daemon).head, head);
    let empty = |s: &DaemonState| s.internal.pipelining.is_empty();
    assert!(daemon.read(empty));
    let worker = spawn_reconcile_worker(daemon.clone());
    daemon.shutdown();
    within(worker).await.expect("the worker ends cleanly");
}
