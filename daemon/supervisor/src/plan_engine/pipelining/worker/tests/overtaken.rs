//! What changes while a lane is being planned or moved, and what that run may still write.

use akort_daemon_runtime::mesh::DispatchState;

use super::*;
use crate::state::MissionMeta;

/// Plans a run, lets `change` happen, then carries the plan out.
async fn overtake<F: Future<Output = ()>>(lane: &Lane, change: impl FnOnce() -> F) -> String {
    let key = lane.ask(None).await;
    let claim = claimed(lane).await;
    let draft = within(plan::draft(&lane.daemon, &claim.seen.facts)).await;
    change().await;
    let carried = carry_out(&lane.daemon, &claim, draft.expect("draft"), StopAt::Settled);
    within(carried).await.expect("carried out");
    key
}

#[tokio::test]
async fn a_tip_that_moves_during_planning_settles_nothing() {
    // Planned as a move, and as a settle in place that would call the lane reconciled.
    for merged_by_hand in [false, true] {
        for rewound in [false, true] {
            let lane = Lane::disjoint().await;
            if merged_by_hand {
                lane.git(&["merge", "-q", "-m", "by hand", &lane.f1]);
            }
            let dep = lane.dep(P);
            let key = overtake(&lane, async || {
                if rewound {
                    lane.git(&["reset", "-q", "--hard", &lane.c1]);
                } else {
                    lane.repo.commit(&lane.tree, &[("n.txt", "later\n")]);
                }
            })
            .await;
            let left_at = lane.clean_tip();
            assert_eq!(lane.dep(P), dep, "nothing was settled");
            assert_eq!(lane.attested(), Some(lane.c2.clone()));
            assert_eq!((lane.open_move(), lane.baseline()), (None, None));
            assert_eq!(lane.row(&key).await, ("pending".to_owned(), 1));

            lane.drain().await;
            let tip = lane.clean_tip();
            lane.assert_settled_at(&tip);
            lane.git(&["merge-base", "--is-ancestor", &left_at, &tip]);
            lane.git(&["merge-base", "--is-ancestor", &lane.f1, &tip]);
        }
    }
}

#[tokio::test]
async fn a_change_of_the_recorded_state_moves_nothing_in_any_checkout() {
    #[derive(Debug, Clone, Copy)]
    enum Change {
        Locator,
        Rebind,
        Owner,
        Dispatch,
        FinalSha,
    }
    use Change::*;
    for change in [Locator, Rebind, Owner, Dispatch, FinalSha] {
        let lane = Lane::disjoint().await;
        let clone = lane.repo.dir().join("clone");
        let shown = clone.to_str().expect("utf8").to_owned();
        lane.repo
            .git(lane.repo.main(), &["clone", "-q", ".", &shown]);
        lane.repo
            .git(&clone, &["branch", N, &format!("origin/{N}")]);
        let (upstream, c1) = (lane.upstream.clone(), lane.c1.clone());
        let key = overtake(&lane, || {
            let clone = clone.clone();
            lane.tx(move |tx| {
                match change {
                    Locator => {
                        let mut node = live_node(tx, N)?;
                        node.worktree_ref = worktree_ref(&upstream);
                        tx.put(node);
                    }
                    Rebind => bind(tx, &clone),
                    Owner => {
                        let meta = MissionMeta {
                            owner_epoch: 2,
                            ..Default::default()
                        };
                        tx.internal().missions.insert(MISSION.to_owned(), meta);
                    }
                    Dispatch => dispatch(tx),
                    FinalSha => {
                        let row = Upstream::Speculative(dep(&c1, Some(&c1)));
                        store::put_upstream(tx, N, P, row)?;
                    }
                }
                Ok(())
            })
        })
        .await;
        assert_eq!(lane.row(&key).await.0, "pending", "{change:?}");
        assert_eq!(lane.clean_tip(), lane.c2, "{change:?}");
        assert_eq!(lane.repo.git(&clone, &["rev-parse", N]), lane.c2);
        assert_eq!((lane.open_move(), lane.baseline()), (None, None));
        assert_eq!(lane.attested(), Some(lane.c2.clone()), "{change:?}");
    }
}

fn dispatch(tx: &Tx) {
    let sql = "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id,
                 peer_env_id, owner_epoch, dispatch_fence, base_sha, dispatched_sha,
                 lease_expires_at, state, updated_cursor)
               VALUES ('d1', ?1, ?2, 'agent', 'peer', 1, 1, 'b', 'd', 0, ?3, 0)";
    let args = [MISSION, N, DispatchState::Running.as_str()];
    tx.sql().execute(sql, args).expect("dispatch");
}

#[tokio::test]
async fn a_lane_on_another_host_is_refused_without_git() {
    let lane = Lane::disjoint().await;
    lane.tx(|tx| {
        dispatch(tx);
        Ok(())
    })
    .await;
    lane.ask(None).await;
    lane.drain().await;
    assert_eq!(lane.refusal().reason, ReconcileReason::RemoteWorktree);
    assert_eq!(lane.clean_tip(), lane.c2);
}

#[tokio::test]
async fn a_lane_that_changes_right_before_the_move_is_not_fast_forwarded() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Change {
        Switched,
        Reset,
        Dirty,
    }
    for change in [Change::Switched, Change::Reset, Change::Dirty] {
        let lane = Lane::disjoint().await;
        let (key, claim, git, record) = planned(&lane).await;
        match change {
            Change::Switched => drop(lane.git(&["switch", "-q", "-c", "other"])),
            Change::Reset => drop(lane.git(&["reset", "-q", "--hard", &lane.c1])),
            Change::Dirty => std::fs::write(lane.tree.join("new.txt"), "mine\n").expect("write"),
        }
        let moved = moves::run(&lane.daemon, &claim, &git, record, StopAt::Settled);
        within(moved).await.expect("ended");
        assert_eq!(lane.open_move(), None, "{change:?}");
        assert_eq!(lane.merges(), 0, "{change:?}");
        let row = lane.row(&key).await.0;
        match change {
            Change::Switched => {
                assert_eq!(
                    (row.as_str(), lane.repo.tip(N)),
                    ("pending", lane.c2.clone())
                );
                assert_eq!(lane.repo.tip("other"), lane.c2);
                assert_eq!(lane.dep(P).state, ReconcileState::None);
            }
            Change::Reset => {
                assert_eq!((row.as_str(), lane.clean_tip()), ("done", lane.c1.clone()));
                assert_eq!(lane.refusal().reason, ReconcileReason::MoveInterrupted);
            }
            Change::Dirty => {
                assert_eq!((row.as_str(), lane.repo.tip(N)), ("done", lane.c2.clone()));
                assert_eq!(lane.refusal().reason, ReconcileReason::WorktreeDirty);
                assert_eq!(lane.refusal().paths, ["new.txt"]);
                assert_eq!(lane.attested(), Some(lane.c2.clone()));
            }
        }
    }
}

#[tokio::test]
async fn a_change_after_the_journal_lets_the_move_finish() {
    let lane = Lane::disjoint().await;
    let (key, claim, git, record) = planned(&lane).await;
    let moved = moves::run(&lane.daemon, &claim, &git, record.clone(), StopAt::RefMoved);
    within(moved).await.expect("moved");
    let marked = lane.f1.clone();
    lane.tx(move |tx| {
        let mark = CodeReady {
            code_ready: true,
            sha: marked,
            branch: Some(P.to_owned()),
            final_sha: None,
        };
        store::put_mark(tx, P, mark)
    })
    .await;
    let closed = moves::land_and_close(&lane.daemon, &claim, &git, record, None);
    within(closed).await.expect("settled");
    let tip = lane.assert_merged_once();
    assert_eq!(
        lane.row(&key).await.0,
        "done",
        "a mark changes nothing here"
    );
    lane.drain().await;
    assert_eq!(lane.assert_merged_once(), tip);
}

#[tokio::test]
async fn a_lane_that_never_holds_still_is_given_up_loudly() {
    let lane = Lane::disjoint().await;
    let key = lane.ask(None).await;
    for claims in 1..=claim::MAX_CLAIMS {
        assert_eq!(lane.dep(P).state, ReconcileState::None);
        let claim = claimed(&lane).await;
        assert_eq!(claim.intent.generation, claims);
        let draft = within(plan::draft(&lane.daemon, &claim.seen.facts)).await;
        lane.repo.commit(&lane.tree, &[]);
        let draft = draft.expect("draft");
        let carried = carry_out(&lane.daemon, &claim, draft, StopAt::Settled);
        within(carried).await.expect("carried out");
    }
    let record = lane.refusal();
    assert_eq!(record.reason, ReconcileReason::GitFailed);
    assert!(record.detail.contains("8 runs"), "{}", record.detail);
    assert_eq!(lane.row(&key).await, ("done".to_owned(), 8));
    assert_eq!(lane.run(StopAt::Settled).await, None);

    lane.ask(None).await;
    lane.drain().await;
    lane.assert_settled_at(&lane.clean_tip());
}

#[tokio::test]
async fn an_explicit_call_settles_nothing_at_a_tip_it_did_not_name() {
    let lane = Lane::disjoint().await;
    lane.git(&["merge", "-q", "-m", "by hand", &lane.f1]);
    let (merged, before) = (lane.clean_tip(), lane.dep(P));
    let named = |tip: &str| {
        Some(ExplicitRequest {
            tip: Some(tip.to_owned()),
            bumps: BTreeMap::new(),
        })
    };
    lane.ask(named(&lane.c2)).await;
    lane.drain().await;
    let refusal = lane.refusal();
    for sha in [&lane.c2, &merged] {
        assert!(refusal.detail.contains(sha), "{}", refusal.detail);
    }
    assert_eq!((lane.dep(P).proof, lane.baseline()), (before.proof, None));
    assert_eq!(lane.attested(), Some(lane.c2.clone()));

    lane.ask(named(&merged)).await;
    lane.drain().await;
    lane.assert_settled_at(&merged);
}

#[tokio::test]
async fn a_failed_recheck_reports_the_git_operation() {
    let lane = Lane::disjoint().await;
    lane.ask(None).await;
    let claim = claimed(&lane).await;
    let draft = within(plan::draft(&lane.daemon, &claim.seen.facts)).await;
    let (main, away) = (lane.repo.main().to_owned(), lane.repo.dir().join("away"));
    std::fs::rename(&main, &away).expect("rename");
    let next = draft.expect("draft").confirm(&lane.daemon, &claim).await;
    std::fs::rename(&away, &main).expect("rename back");
    let why = match next {
        Next::Replan(why) => why.to_string(),
        Next::Settle(settlement, _) => format!("{:?}", settlement.plan),
        Next::Move { .. } => panic!("the repository was gone"),
    };
    assert!(why.contains("git ") && why.contains("failed"), "{why}");
}

#[tokio::test]
async fn a_reset_during_the_last_look_at_the_files_is_not_fast_forwarded() {
    let lane = Lane::disjoint().await;
    let (_, claim, git, record) = planned(&lane).await;
    git.after_status(lane.resetting_to(&lane.c1));
    let moved = moves::run(&lane.daemon, &claim, &git, record, StopAt::Settled);
    within(moved).await.expect("ended");
    assert_eq!((lane.clean_tip(), lane.merges()), (lane.c1.clone(), 0));
    assert_eq!(lane.refusal().reason, ReconcileReason::MoveInterrupted);
}
