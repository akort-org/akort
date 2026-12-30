use crate::plan_engine::pipelining::UnlockOn;
use akort_proto::v1::IssueCode;

use super::*;

mod tip;
use crate::error::Rejection;
use crate::plan_engine::pipelining::command::TipAdmission;
use crate::plan_engine::pipelining::test_support::completion_head;
use crate::plan_engine::review_gates::{
    current_pr, land_lane, mark_done, mark_done_admitted, mark_done_blockers,
};
use crate::plan_engine::test_support::link_pr;

#[tokio::test]
async fn node_without_deps_or_mark_is_untouched_by_speculation_elsewhere() {
    in_tx(|tx| {
        landable(tx, false);
        put_node(tx, "plain", false, false);
        assert!(blockers(tx.state(), tx.env, "plain").is_empty());
        assert!(!has_obligations(tx.state(), "plain"));
        let plain = node(tx, "plain");
        assert!(!needs_local_tip(tx.state(), &plain));
        let mark = completion_head(tx, &plain, &TipAdmission::NotNeeded).expect("no tip needed");
        assert_eq!(mark, None);
        let done = mark_done(tx, &mark_done_request("plain"));
        assert!(done.is_ok(), "a plain node completes with no evidence");
    })
    .await;
}

#[tokio::test]
async fn obligations_and_the_local_tip_follow_rows_edges_and_marks() {
    in_tx(|tx| {
        put_node(tx, UPSTREAM, false, false);
        put_node(tx, LANE, false, false);
        put_edge(tx, UPSTREAM, UnlockOn::CodeReady);
        let needs_tip = |tx: &Tx, id: &str| needs_local_tip(tx.state(), &node(tx, id));
        assert!(has_obligations(tx.state(), LANE), "unrecorded edge");
        assert!(needs_tip(tx, LANE));
        assert!(!has_obligations(tx.state(), UPSTREAM));
        assert!(!needs_tip(tx, UPSTREAM));
        mark(tx, UPSTREAM);
        assert!(!has_obligations(tx.state(), UPSTREAM));
        assert!(needs_tip(tx, UPSTREAM), "marked");
        put_upstream(tx, LANE, UPSTREAM, Upstream::AfterDone).expect("upstream");
        assert!(!has_obligations(tx.state(), LANE));
        assert!(!needs_tip(tx, LANE));
        edit_dep(tx, |_| {});
        assert!(has_obligations(tx.state(), LANE), "speculative dep");
        assert!(needs_tip(tx, LANE));
        edit_node(tx, LANE, |node| node.requires_pr = Some(true));
        assert!(
            !needs_tip(tx, LANE),
            "a PR node completes on the forge head"
        );
    })
    .await;
}

fn pr_id(tx: &Tx) -> Option<String> {
    let current = current_pr(tx.state(), LANE).ok().flatten();
    current.map(|pr| crate::state::ref_id(&pr.r#ref))
}

fn link(tx: &mut Tx, number: u64) -> String {
    let request = v1::LinkPrRequest {
        meta: meta(LANE),
        repo_id: "repo".to_owned(),
        number,
    };
    link_pr(tx, &request).expect("linked");
    format!("pr-repo-{number}")
}

fn verify_at(tx: &mut Tx, head_sha: String) -> Result<(), Rejection> {
    let request = v1::PlanVerifyLaneRequest {
        meta: meta(LANE),
        baseline_ref: Some(tx.make_ref("baselines", &c1(), 0)),
        head_sha,
    };
    crate::plan_engine::verify::plan_verify_lane(tx, &request).map(drop)
}

/// `None` removes the order; every other one names the two linked PRs wrongly.
const CORRUPT_ORDERS: [Option<&[&str]>; 6] = [
    None,
    Some(&[]),
    Some(&["pr-repo-248"]),
    Some(&["pr-repo-249", "pr-other-1"]),
    Some(&["pr-repo-248", "pr-repo-248"]),
    Some(&["pr-repo-249", "pr-repo-248", "pr-other-1"]),
];

/// All the evidence is at `head()`, where both PRs merged, so either PR would finish the lane.
#[tokio::test]
async fn a_lane_with_a_corrupt_pr_order_is_refused_by_every_judgement() {
    for obliged in [true, false] {
        for order in CORRUPT_ORDERS {
            in_tx(move |tx| corrupt_order_is_refused(tx, obliged, order)).await;
        }
    }
}

fn corrupt_order_is_refused(tx: &mut Tx, obliged: bool, order: Option<&[&str]>) {
    let case = format!("obliged {obliged}, {order:?}");
    landable(tx, true);
    if !obliged {
        put_upstream(tx, LANE, UPSTREAM, Upstream::AfterDone).expect("upstream");
    }
    assert_eq!(has_obligations(tx.state(), LANE), obliged);
    tx.remove::<v1::PullRequest>("pr-a");
    for number in [249, 248] {
        let id = link(tx, number);
        put_pr(tx, &id, &head(), MergeQueueState::Merged);
    }
    edit_meta(tx, LANE, |meta| {
        meta.attestation.as_mut().expect("attested").attempt_id = "attempt".to_owned();
    });
    let stage = v1::Stage {
        owner: Some(tx.make_ref("plan_nodes", LANE, 0)),
        ..Default::default()
    };
    let check = v1::StageCheck {
        expected_kind: "verification".to_owned(),
        ..Default::default()
    };
    let evidence = tx.make_ref("attestations", "attempt", 0);
    let stage_check = |tx: &Tx| {
        akort_daemon_mission::mission::test_support::bind_evidence(tx, &check, &stage, &evidence)
    };
    stage_check(tx).expect("248 binds the evidence");
    assert_eq!(reasons(tx, LANE), [""; 0], "{case}");

    let orders = &mut tx.internal().lane_pr_order;
    match order {
        Some(ids) => {
            let ids = ids.iter().map(|id| (*id).to_owned()).collect();
            orders.insert(LANE.to_owned(), ids);
        }
        None => {
            orders.remove(LANE);
        }
    }
    let blocked = reasons(tx, LANE);
    let corrupt = blocked.iter().filter(|r| *r == "lane_pr_order_corrupt");
    assert_eq!(corrupt.count(), 1, "{case}: {blocked:?}");
    let refusals = [
        mark_done(tx, &mark_done_request(LANE)).map(drop),
        mark_done(tx, &tip::witnessed(&head())).map(drop),
        land_lane(tx, &land_request()).map(drop),
        verify_at(tx, head()),
        stage_check(tx),
    ];
    for (index, refused) in refusals.into_iter().enumerate() {
        let refused = refused.expect_err("corrupt order");
        assert_eq!(
            refused.code(),
            Some(IssueCode::GateBlocked),
            "{case}, {index}"
        );
    }
    assert_eq!(pr_id(tx), None, "{case}");
    assert!(!is_done(tx, LANE), "{case}");
}

/// The old PR merged at `head()`, where all the evidence is; its follow-up merged outside akort, unverified, at `other()`.
#[tokio::test]
async fn an_older_merged_pr_never_judges_the_lane_again() {
    for (old, next) in [(248, 249), (249, 248)] {
        in_tx(move |tx| {
            landable(tx, true);
            tx.remove::<v1::PullRequest>("pr-a");
            mark(tx, LANE);
            let old = link(tx, old);
            put_pr(tx, &old, &head(), MergeQueueState::Merged);
            let open = mark_done_blockers(tx.state(), tx.sql, tx.env, LANE).expect("blockers");
            assert!(open.is_empty(), "the old PR alone could finish the lane");

            let next = link(tx, next);
            for queue in [MergeQueueState::NotQueued, MergeQueueState::Merged] {
                put_pr(tx, &next, &other(), queue);
                assert_eq!(pr_id(tx).as_ref(), Some(&next));
                assert_eq!(
                    evidence_head(tx.state(), &node(tx, LANE)),
                    Ok(Some(&*other()))
                );
                assert!(mark_done(tx, &mark_done_request(LANE)).is_err());
                let mut land = land_request();
                assert!(land_lane(tx, &land).is_err(), "the old head");
                land.head_sha = other();
                assert!(land_lane(tx, &land).is_err(), "unverified");
            }
            assert!(!is_done(tx, LANE));
            let mark = tx.internal_ref().pipelining.mark(LANE).cloned();
            assert_eq!(mark.expect("mark").final_sha, None);

            for _ in 0..2 {
                let off = verify_at(tx, head()).expect_err("the old PR's head");
                assert_eq!(off.code(), Some(IssueCode::StaleTurn));
                verify_at(tx, other()).expect("the follow-up's head");
                edit_meta(tx, LANE, |meta| meta.attestation = None);
            }
        })
        .await;
    }
}

/// `link_pr` leaves the head empty until the forge sync first observes the PR.
#[tokio::test]
async fn a_pr_not_observed_yet_has_no_head_to_judge_or_finish_on() {
    in_tx(|tx| {
        landable(tx, true);
        put_pr(tx, "pr-a", "", MergeQueueState::NotQueued);
        assert_eq!(evidence_head(tx.state(), &node(tx, LANE)), Ok(None));
        let f1 = completion_head(tx, &node(tx, LANE), &TipAdmission::NotNeeded);
        assert_eq!(f1.expect("no head"), None);
        assert!(land_lane(tx, &land_request()).is_err());
        let mut unnamed = land_request();
        unnamed.head_sha = String::new();
        assert!(land_lane(tx, &unnamed).is_err());

        // Even evidence that names no commit either must not match it.
        attest(tx, LANE, "");
        approve(tx, LANE, "");
        edit_dep(tx, |dep| {
            dep.proof.as_mut().expect("proof").tip = String::new()
        });
        for queue in [MergeQueueState::NotQueued, MergeQueueState::Merged] {
            put_pr(tx, "pr-a", "", queue);
            assert!(reasons(tx, LANE).contains(&LINEAGE_UNPROVEN.to_owned()));
            assert!(mark_done(tx, &mark_done_request(LANE)).is_err());
        }
        assert!(tx.rows::<v1::LandingStage>().is_empty() && !is_done(tx, LANE));
    })
    .await;
}

fn meta(node_id: &str) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(v1::Target {
            node_id: Some(node_id.to_owned()),
            ..Default::default()
        }),
        expected_revision: 1,
        ..Default::default()
    })
}

fn mark_done_request(node_id: &str) -> v1::MarkDoneRequest {
    v1::MarkDoneRequest {
        meta: meta(node_id),
        attestation: None,
    }
}

fn land_request() -> v1::LandLaneRequest {
    v1::LandLaneRequest {
        meta: meta(LANE),
        head_sha: head(),
        ..Default::default()
    }
}

fn is_done(tx: &Tx, node_id: &str) -> bool {
    tx.internal_ref().nodes[node_id].done
}

fn blocking_kind(rejection: &Rejection) -> Option<&str> {
    rejection
        .issue()
        .blockers
        .as_ref()
        .map(|row| row.kind.as_str())
}

#[tokio::test]
async fn pr_less_lane_is_not_done_without_a_bound_tip() {
    in_tx(|tx| {
        landable(tx, false);
        let request = mark_done_request(LANE);
        let foreign = mark_done_admitted(tx, &request, admitted(&head())).expect_err("no binding");
        assert_eq!(foreign.code(), Some(IssueCode::RevisionConflict));
        let unread = mark_done(tx, &request).expect_err("no tip was read");
        assert_eq!(unread.code(), Some(IssueCode::RevisionConflict));
        let elsewhere = mark_done_admitted(tx, &request, failed_read(Some(repo()), None))
            .expect_err("rebound since the read");
        assert_eq!(elsewhere.code(), Some(IssueCode::RevisionConflict));
        let unresolved =
            mark_done_admitted(tx, &request, failed_read(None, None)).expect_err("unresolved");
        assert_eq!(unresolved.code(), Some(IssueCode::GateBlocked));
        assert_eq!(blocking_kind(&unresolved), Some(LOCAL_TIP_UNRESOLVED));
        assert!(!is_done(tx, LANE));
    })
    .await;
}

#[tokio::test]
async fn mark_done_and_land_lane_refuse_an_unsettled_pr_lane() {
    in_tx(|tx| {
        landable(tx, true);
        edit_dep(tx, |dep| {
            dep.state = ReconcileState::NeedsReconcile(needs())
        });
        let land = land_request();
        let refused = land_lane(tx, &land).expect_err("unsettled");
        assert_eq!(refused.code(), Some(IssueCode::GateBlocked));
        assert!(tx.rows::<v1::LandingStage>().is_empty());

        put_pr(tx, "pr-a", &head(), MergeQueueState::Merged);
        let refused = mark_done(tx, &mark_done_request(LANE)).expect_err("unsettled");
        assert_eq!(blocking_kind(&refused), Some("lane_blockers"));
        assert!(!is_done(tx, LANE));
    })
    .await;
}

#[tokio::test]
async fn settled_pr_lane_lands_and_completes_on_the_forge_head() {
    in_tx(|tx| {
        landable(tx, true);
        let f1 = completion_head(tx, &node(tx, LANE), &TipAdmission::NotNeeded).expect("head");
        assert_eq!(f1, Some(head()));
        let land = land_request();
        assert!(land_lane(tx, &land).is_ok());
        assert_eq!(tx.rows::<v1::LandingStage>().len(), 3);

        put_pr(tx, "pr-a", &head(), MergeQueueState::Merged);
        let open = mark_done_blockers(tx.state(), tx.sql, tx.env, LANE).expect("blockers");
        assert!(open.is_empty());
        assert!(mark_done(tx, &mark_done_request(LANE)).is_ok());
        assert!(is_done(tx, LANE));
    })
    .await;
}
