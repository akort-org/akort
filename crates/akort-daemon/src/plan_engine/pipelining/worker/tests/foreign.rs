//! A worktree path that now holds something other than the lane's own checkout.

use super::*;

/// Moves the lane's checkout away and puts a clean clone on the same branch at its path.
fn replace_with_clone(lane: &Lane) -> PathBuf {
    let away = lane.repo.dir().join("away");
    std::fs::rename(&lane.tree, &away).expect("move the checkout away");
    let shown = lane.tree.to_str().expect("utf8");
    let main = lane.repo.main();
    lane.repo.git(
        main,
        &["clone", "-q", "-b", N, main.to_str().expect("utf8"), shown],
    );
    assert_eq!(lane.clean_tip_of(&lane.tree), lane.c2);
    away
}

fn refs(lane: &Lane, dir: &Path) -> String {
    lane.repo
        .git(dir, &["for-each-ref", "refs/heads", "refs/remotes"])
}

#[tokio::test]
async fn a_clone_at_the_lanes_path_is_never_moved() {
    let lane = Lane::disjoint().await;
    replace_with_clone(&lane);
    let before = (refs(&lane, lane.repo.main()), refs(&lane, &lane.tree));
    lane.ask(None).await;
    lane.drain().await;
    assert_eq!(lane.refusal().reason, ReconcileReason::WorktreeUnresolved);
    let after = (refs(&lane, lane.repo.main()), refs(&lane, &lane.tree));
    assert_eq!(after, before);
    assert_eq!(lane.clean_tip_of(&lane.tree), lane.c2);
    assert_eq!((lane.open_move(), lane.baseline()), (None, None));
}

#[tokio::test]
async fn a_clone_that_appears_after_the_plan_is_not_moved_either() {
    for crash in [false, true] {
        let mut lane = Lane::disjoint().await;
        let (_, claim, git, record) = planned(&lane).await;
        if crash {
            let run = moves::run(
                &lane.daemon,
                &claim,
                &git,
                record.clone(),
                StopAt::Journaled,
            );
            within(run).await.expect("journaled");
        }
        replace_with_clone(&lane);
        let before = (refs(&lane, lane.repo.main()), refs(&lane, &lane.tree));
        if crash {
            lane.restart();
            lane.recover().await;
        } else {
            let run = moves::run(&lane.daemon, &claim, &git, record, StopAt::Settled);
            within(run).await.expect("ended");
        }
        let after = (refs(&lane, lane.repo.main()), refs(&lane, &lane.tree));
        assert_eq!(after, before, "crash: {crash}");
        assert_eq!(lane.clean_tip_of(&lane.tree), lane.c2);
        assert_eq!(lane.refusal().reason, ReconcileReason::WorktreeUnresolved);
        assert_eq!(lane.open_move(), None);
        assert_eq!(lane.attested(), Some(lane.c2.clone()), "nothing moved");
    }
}

/// A clone of the bound repository, bound to the project in its place.
async fn rebind(lane: &Lane) -> PathBuf {
    let clone = lane.repo.dir().join("clone");
    let shown = clone.to_str().expect("utf8").to_owned();
    let main = lane.repo.main();
    lane.repo.git(main, &["clone", "-q", ".", &shown]);
    let to = clone.clone();
    lane.tx(move |tx| {
        bind(tx, &to);
        Ok(())
    })
    .await;
    clone
}

#[tokio::test]
async fn a_rebind_after_the_journal_drops_the_plan_but_not_the_moved_evidence() {
    for crash in [false, true] {
        let mut lane = Lane::disjoint().await;
        let (key, claim, git, record) = planned(&lane).await;
        let run = moves::run(&lane.daemon, &claim, &git, record.clone(), StopAt::RefMoved);
        within(run).await.expect("moved");
        let before = lane.dep(P);
        rebind(&lane).await;
        if crash {
            lane.restart();
            lane.recover().await;
        } else {
            let closed = moves::land_and_close(&lane.daemon, &claim, &git, record.clone(), None);
            within(closed).await.expect("closed");
        }
        assert_eq!(lane.clean_tip(), record.new_tip, "the move happened");
        assert_eq!(lane.dep(P), before, "crash: {crash}");
        assert_eq!((lane.open_move(), lane.baseline()), (None, None));
        assert_eq!((lane.attested(), lane.node().verdict), (None, None));
        assert_eq!(lane.row(&key).await.0, "pending");
        lane.drain().await;
        assert_eq!(lane.refusal().reason, ReconcileReason::WorktreeUnresolved);
    }
}

#[tokio::test]
async fn a_baseline_adopted_after_the_journal_drops_the_plan() {
    let mut lane = Lane::disjoint().await;
    lane.ask(None).await;
    lane.run(StopAt::RefMoved).await;
    let c2 = lane.c2.clone();
    lane.tx(move |tx| adopt(tx, &c2)).await;
    let before = lane.dep(P);
    lane.restart();
    lane.recover().await;
    assert_eq!((lane.dep(P), lane.baseline()), (before, None));
    assert_eq!((lane.open_move(), lane.attested()), (None, None));
    lane.drain().await;
    lane.assert_settled_at(&lane.clean_tip());
    let built = lane.baseline().expect("baseline").sha;
    let parents = lane.git(&["show", "-s", "--format=%P", &built]);
    assert_eq!(parents, format!("{} {}", lane.c2, lane.f1));
}
