//! Explicit calls that the daemon itself overtakes, with and without a crash.

use super::super::super::intent_note;
use super::*;

/// An explicit call that names `tip` and saw no bump.
fn naming(tip: &str) -> Option<ExplicitRequest> {
    Some(ExplicitRequest {
        tip: Some(tip.to_owned()),
        bumps: BTreeMap::new(),
    })
}

impl Lane {
    async fn pending(&self) -> i64 {
        let query = "SELECT COUNT(*) FROM outbox WHERE kind = 'plan_reconcile' AND state != 'done'";
        let read =
            move |sql: &rusqlite::Connection| Ok(sql.query_row(query, [], |row| row.get(0))?);
        self.daemon.query_ledger(read).await.expect("count")
    }

    async fn assert_finished(&self, key: &str) {
        let waited = wait_intent(&self.daemon, key, Duration::ZERO).await;
        assert!(waited.expect("wait"), "{key} is still open");
    }

    async fn note(&self, key: &str) -> Option<String> {
        intent_note(&self.daemon, key).await.expect("note")
    }
}

#[tokio::test]
async fn a_call_whose_own_move_was_recovered_is_finished_and_not_run_again() {
    let mut lane = Lane::disjoint().await;
    let key = lane.ask(naming(&lane.c2)).await;
    lane.run(StopAt::RefMoved).await;
    lane.restart();
    lane.recover().await;
    let tip = lane.assert_merged_once();
    lane.assert_finished(&key).await;
    assert_eq!(lane.pending().await, 0, "nothing is left to do");
    lane.drain().await;
    assert_eq!(lane.assert_merged_once(), tip);
    assert_eq!(lane.note(&key).await, None, "its own move is no surprise");
}

#[tokio::test]
async fn a_call_whose_move_never_ran_runs_again() {
    let mut lane = Lane::disjoint().await;
    let key = lane.ask(naming(&lane.c2)).await;
    lane.run(StopAt::Journaled).await;
    lane.restart();
    lane.recover().await;
    assert_eq!(lane.row(&key).await, ("pending".to_owned(), 1));
    assert_eq!(lane.pending().await, 1);
    lane.drain().await;
    lane.assert_merged_once();
    lane.assert_finished(&key).await;
}

#[tokio::test]
async fn a_call_with_a_void_plan_is_finished_and_the_rest_runs_in_the_background() {
    for crash in [false, true] {
        let mut lane = Lane::disjoint().await;
        let key = lane.ask(naming(&lane.c2)).await;
        let claim = claimed(&lane).await;
        let draft = within(plan::draft(&lane.daemon, &claim.seen.facts)).await;
        let next = draft.expect("draft").confirm(&lane.daemon, &claim).await;
        let Next::Move { git, record } = next else {
            panic!("expected a move");
        };
        let run = moves::run(&lane.daemon, &claim, &git, record.clone(), StopAt::RefMoved);
        within(run).await.expect("moved");
        let c2 = lane.c2.clone();
        lane.tx(move |tx| adopt(tx, &c2)).await;
        if crash {
            lane.restart();
            lane.recover().await;
        } else {
            let closed = moves::land_and_close(&lane.daemon, &claim, &git, record, None);
            within(closed).await.expect("closed");
        }
        assert_eq!(lane.dep(P).state, ReconcileState::None, "crash: {crash}");
        lane.assert_finished(&key).await;
        assert_eq!(lane.pending().await, 1);
        lane.drain().await;
        lane.assert_merged_once();
    }
}

#[tokio::test]
async fn a_commit_on_top_of_a_crashed_call_settles_in_the_background() {
    let mut lane = Lane::disjoint().await;
    let key = lane.ask(naming(&lane.c2)).await;
    lane.run(StopAt::RefMoved).await;
    let on_top = lane.repo.commit(&lane.tree, &[("n.txt", "later\n")]);
    lane.restart();
    lane.recover().await;
    assert_eq!(lane.refusal().reason, ReconcileReason::MoveInterrupted);
    lane.assert_finished(&key).await;
    lane.drain().await;
    lane.assert_settled_at(&on_top);
}

#[tokio::test]
async fn a_call_queued_behind_the_run_that_moved_the_lane_keeps_it_settled() {
    let lane = Lane::disjoint().await;
    lane.ask(None).await;
    let key = lane.ask(naming(&lane.c2)).await;
    lane.drain().await;
    let tip = lane.assert_merged_once();
    lane.assert_finished(&key).await;
    let note = lane.note(&key).await.expect("the caller is told");
    for sha in [&lane.c2, &tip] {
        assert!(note.contains(sha), "{note}");
    }
}

#[tokio::test]
async fn an_overtaken_call_never_acknowledges_a_bump() {
    let (lane, adapted) = bumps::adapted().await;
    // It names the tip from before the adaptation and the bump that is still live.
    let key = lane.ask(bumps::request(&lane.c2, bumps::bump(1, 2))).await;
    lane.drain().await;
    let dep = lane.dep(P);
    assert_eq!(dep.consumed_contracts["api"], 1);
    assert_eq!(dep.bump.expect("still observed").bumps, bumps::bump(1, 2));
    assert_eq!(lane.refusal().reason, ReconcileReason::ContractBumped);
    assert_eq!(lane.merges(), 0);
    let note = lane.note(&key).await.expect("the caller is told");
    assert!(note.contains(&lane.c2) && note.contains(&adapted), "{note}");
}
