//! Every row of the crash table: the daemon dies, the next one recovers and converges.

use super::*;

/// Dies at `stop`, restarts, and returns the journaled move.
async fn crashed(lane: &mut Lane, stop: StopAt) -> (String, Move) {
    let key = lane.ask(None).await;
    assert_eq!(lane.run(stop).await, Some(key.clone()));
    lane.restart();
    let record = lane.open_move().expect("the journal is durable");
    assert_eq!(record.old_tip, lane.c2);
    assert_eq!(lane.row(&key).await, ("claimed".to_owned(), 1));
    assert_eq!(lane.run(StopAt::Settled).await, None, "nothing is pending");
    (key, record)
}

#[tokio::test]
async fn a_claim_that_died_while_planning_runs_again() {
    let mut lane = Lane::disjoint().await;
    let key = lane.ask(None).await;
    let claim = lane.tx(claim::next).await.expect("claimed");
    let draft = plan::draft(&lane.daemon, &claim.seen.facts).await;
    // The baseline ref is written and nothing settles it.
    let next = draft.expect("draft").confirm(&lane.daemon, &claim).await;
    assert!(matches!(next, Next::Move { .. }));
    let refs = ["for-each-ref", "--format=%(objectname)", "refs/akort/"];
    assert_eq!(lane.git(&refs), lane.f1);

    lane.restart();
    assert_eq!(lane.run(StopAt::Settled).await, None);
    lane.recover().await;
    assert_eq!(lane.row(&key).await, ("pending".to_owned(), 1));
    lane.drain().await;
    lane.assert_merged_once();
    assert_eq!(lane.git(&refs), lane.f1);
    assert_eq!(lane.row(&key).await, ("done".to_owned(), 2));
}

#[tokio::test]
async fn a_journaled_move_git_never_ran_is_planned_again() {
    let mut lane = Lane::disjoint().await;
    let (key, _) = crashed(&mut lane, StopAt::Journaled).await;
    assert_eq!(lane.clean_tip(), lane.c2);
    lane.recover().await;
    lane.assert_untouched();
    assert_eq!(lane.row(&key).await.0, "pending");
    lane.drain().await;
    lane.assert_merged_once();
}

#[tokio::test]
async fn a_fast_forward_that_died_half_way_is_reported_and_loses_nothing() {
    for index_written in [false, true] {
        let mut lane = Lane::disjoint().await;
        let (key, record) = crashed(&mut lane, StopAt::Journaled).await;
        if index_written {
            lane.git(&["read-tree", "-m", "-u", "HEAD", &record.new_tip]);
        } else {
            std::fs::write(lane.tree.join("p.txt"), "final\n").expect("write");
        }
        lane.recover().await;
        let refusal = lane.refusal();
        assert_eq!(refusal.reason, ReconcileReason::WorktreeDirty);
        assert_eq!(refusal.paths, ["p.txt"]);
        assert_eq!(
            (lane.open_move(), lane.repo.tip(N)),
            (None, lane.c2.clone())
        );

        lane.drain().await;
        assert_eq!(lane.refusal().reason, ReconcileReason::WorktreeDirty);
        assert_eq!(lane.repo.tip(N), lane.c2);
        assert_eq!(lane.row(&key).await.0, "done");

        lane.git(&["restore", "--staged", "--worktree", ":/"]);
        lane.ask(None).await;
        lane.drain().await;
        lane.assert_merged_once();
    }
}

#[tokio::test]
async fn a_ref_that_moved_is_settled_from_the_journal() {
    let mut lane = Lane::disjoint().await;
    // A first reviewer is at work, so there is no verdict that names a commit.
    lane.tx(|tx| {
        let mut node = live_node(tx, N)?;
        (node.verdict, node.reviewed_sha) = (None, None);
        tx.put(node);
        Ok(())
    })
    .await;
    let generation = lane.node().review_generation;
    let (key, record) = crashed(&mut lane, StopAt::RefMoved).await;
    assert_eq!(lane.clean_tip(), record.new_tip);
    assert_eq!(lane.attested(), Some(lane.c2.clone()), "not settled yet");

    lane.recover().await;
    assert_eq!(lane.assert_merged_once(), record.new_tip);
    assert!(lane.node().review_generation > generation);
    assert_eq!(lane.row(&key).await.0, "pending");
    lane.drain().await;
    assert_eq!(lane.assert_merged_once(), record.new_tip);
    lane.recover().await;
    assert_eq!(lane.run(StopAt::Settled).await, None, "it converged");
}

#[tokio::test]
async fn a_commit_on_top_of_an_unsettled_move_is_judged_by_ancestry() {
    let mut lane = Lane::disjoint().await;
    let (_, record) = crashed(&mut lane, StopAt::RefMoved).await;
    let on_top = lane.repo.commit(&lane.tree, &[("n.txt", "later\n")]);
    lane.recover().await;
    let refusal = lane.refusal();
    assert_eq!(refusal.reason, ReconcileReason::MoveInterrupted);
    for sha in [&record.old_tip, &record.new_tip, &on_top] {
        assert!(refusal.detail.contains(sha.as_str()), "{}", refusal.detail);
    }
    assert_eq!((lane.attested(), lane.node().verdict), (None, None));

    lane.drain().await;
    assert_eq!(lane.clean_tip(), on_top);
    lane.assert_settled_at(&on_top);
    assert_eq!(lane.merges(), 1);
}

#[tokio::test]
async fn an_unreadable_repository_or_a_missing_branch_never_blocks_the_boot() {
    for branch_gone in [false, true] {
        let mut lane = Lane::disjoint().await;
        crashed(&mut lane, StopAt::Journaled).await;
        let (main, away) = (lane.repo.main().to_owned(), lane.repo.dir().join("away"));
        if branch_gone {
            lane.git(&["checkout", "-q", "--detach"]);
            lane.git(&["branch", "-D", N]);
        } else {
            std::fs::rename(&main, &away).expect("rename");
        }
        lane.recover().await;
        assert_eq!(lane.refusal().reason, ReconcileReason::MoveInterrupted);
        assert_eq!((lane.open_move(), lane.attested()), (None, None));
        lane.drain().await;
        let expected = if branch_gone {
            ReconcileReason::WorktreeDetached
        } else {
            ReconcileReason::GitFailed
        };
        assert_eq!(lane.refusal().reason, expected);

        if branch_gone {
            lane.git(&["checkout", "-q", "-b", N]);
        } else {
            std::fs::rename(&away, &main).expect("rename back");
        }
        lane.ask(None).await;
        lane.drain().await;
        lane.assert_merged_once();
    }
}

#[tokio::test]
async fn a_move_without_an_intent_is_resolved_and_run() {
    let mut lane = Lane::disjoint().await;
    let (key, _) = crashed(&mut lane, StopAt::Journaled).await;
    lane.tx(move |tx| {
        let retire = "UPDATE outbox SET state = 'done' WHERE intent_key = ?1";
        assert_eq!(tx.sql().execute(retire, [key]).expect("retire"), 1);
        Ok(())
    })
    .await;
    lane.recover().await;
    lane.drain().await;
    lane.assert_merged_once();
}

#[tokio::test]
async fn a_new_run_first_resolves_the_open_move_of_its_lane() {
    let lane = Lane::disjoint().await;
    lane.ask(None).await;
    lane.run(StopAt::RefMoved).await;
    lane.ask(None).await;
    lane.drain().await;
    lane.assert_merged_once();
}

#[tokio::test]
async fn an_upstream_that_finishes_before_the_settle_is_not_lost() {
    let mut lane = Lane::disjoint().await;
    let (c1, c2) = (lane.c1.clone(), lane.c2.clone());
    // `q` was marked at the same commit and is still at work.
    lane.tx(move |tx| {
        node(tx, "q")?;
        let mark = CodeReady {
            code_ready: true,
            sha: c1.clone(),
            branch: None,
            final_sha: None,
        };
        store::put_mark(tx, "q", mark)?;
        let dep = SpeculativeDep {
            proof: proof(&c1, &c2),
            ..dep(&c1, None)
        };
        store::put_upstream(tx, N, "q", Upstream::Speculative(dep))
    })
    .await;
    crashed(&mut lane, StopAt::RefMoved).await;
    let c1 = lane.c1.clone();
    lane.tx(move |tx| hooks::on_done(tx, "q", Some(&c1))).await;
    assert_eq!(lane.dep("q").state, ReconcileState::Clean);
    let finished = lane.dep("q");
    lane.recover().await;
    assert_eq!(lane.dep("q"), finished, "recovery overwrote a newer state");
    assert_eq!((lane.open_move(), lane.attested()), (None, None));
    lane.drain().await;
    let tip = lane.assert_merged_once();
    assert_eq!(lane.dep("q").state, ReconcileState::Clean);
    assert_eq!(lane.dep("q").proof, proof(&lane.c1, &tip));
}
