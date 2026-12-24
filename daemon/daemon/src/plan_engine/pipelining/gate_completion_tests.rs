use crate::plan_engine::pipelining::UnlockOn;
use std::path::PathBuf;

use akort_proto::v1::IssueCode;

use super::*;

#[path = "gate_tip_tests.rs"]
mod tip;
use crate::plan_engine::review_gates::{
    CURRENT_PR_UNKNOWN, land_lane, mark_done, mark_done_admitted, mark_done_blockers,
};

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
    lane_pr(tx.state(), LANE).map(|pr| crate::state::ref_id(&pr.r#ref))
}

fn link(tx: &mut Tx, number: u64) -> String {
    let request = v1::LinkPrRequest {
        meta: meta(LANE),
        repo_id: "repo".to_owned(),
        number,
    };
    crate::plan_engine::link_pr(tx, &request).expect("linked");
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

#[tokio::test]
async fn an_unknown_current_pr_refuses_every_judgement_until_a_relink() {
    in_tx(|tx| {
        landable(tx, true);
        tx.remove::<v1::PullRequest>("pr-a");
        let (old, next) = (link(tx, 249), link(tx, 248));
        for id in [&old, &next] {
            put_pr(tx, id, &head(), MergeQueueState::Merged);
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
        let stage_check =
            |tx: &Tx| crate::mission::control::bind_evidence(tx, &check, &stage, &evidence);
        stage_check(tx).expect("248 binds the evidence");

        tx.internal().lane_pr_order.clear();
        assert_eq!(reasons(tx, LANE), [CURRENT_PR_UNKNOWN, LINEAGE_UNPROVEN]);
        let refusals = [
            mark_done(tx, &mark_done_request(LANE)).map(drop),
            mark_done(tx, &tip::witnessed(&head())).map(drop),
            land_lane(tx, &land_request()).map(drop),
            verify_at(tx, head()),
            stage_check(tx),
        ];
        for (index, refused) in refusals.into_iter().enumerate() {
            let refused = refused.expect_err("unknown");
            assert_eq!(blocking_kind(&refused), Some(CURRENT_PR_UNKNOWN), "{index}");
        }
        assert!(!is_done(tx, LANE));

        assert_eq!(link(tx, 248), next);
        assert_eq!(pr_id(tx), Some(next));
        stage_check(tx).expect("bound again");
        assert!(mark_done(tx, &mark_done_request(LANE)).is_ok());
    })
    .await;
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
                assert_eq!(evidence_head(tx.state(), &node(tx, LANE)), Some(&*other()));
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

fn repo() -> RepoBinding {
    RepoBinding {
        project_id: "project".to_owned(),
        repo_root: PathBuf::from("/repo"),
    }
}

fn admitted(tip: &str) -> TipAdmission {
    TipAdmission::Tip {
        repo: repo(),
        locator: Locator::Branch("lane".to_owned()),
        tip: tip.to_owned(),
    }
}

/// `link_pr` leaves the head empty until the forge sync first observes the PR.
#[tokio::test]
async fn a_pr_not_observed_yet_has_no_head_to_judge_or_finish_on() {
    in_tx(|tx| {
        landable(tx, true);
        put_pr(tx, "pr-a", "", MergeQueueState::NotQueued);
        assert_eq!(evidence_head(tx.state(), &node(tx, LANE)), None);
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

/// A read that failed after it was given `repo` and `locator`.
fn failed_read(repo: Option<RepoBinding>, locator: Option<Locator>) -> TipAdmission {
    TipAdmission::Unresolved {
        repo,
        locator,
        needs: needs(),
    }
}

#[test]
fn admitted_tip_binds_only_where_the_lane_lives_and_at_the_evidence() {
    let (current, locator) = (repo(), Locator::Branch("lane".to_owned()));
    let (tip, evidence) = (admitted(&head()), head());
    let bind = |tip, repo, locator, head| bind_tip(tip, repo, locator, head);
    assert_eq!(
        bind(&tip, Some(&current), Some(&locator), Some(&evidence)),
        Ok(evidence.as_str())
    );
    assert_eq!(
        bind(
            &TipAdmission::NotNeeded,
            Some(&current),
            Some(&locator),
            Some(&evidence)
        ),
        Err(Unbound::Stale)
    );
    let rebound = [
        RepoBinding {
            repo_root: PathBuf::from("/clone"),
            ..repo()
        },
        RepoBinding {
            project_id: "elsewhere".to_owned(),
            ..repo()
        },
    ];
    for repo in rebound.iter().map(Some).chain([None]) {
        assert_eq!(
            bind(&tip, repo, Some(&locator), Some(&evidence)),
            Err(Unbound::Stale)
        );
    }
    let moved = Locator::Worktree(PathBuf::from("/lane"));
    for locator in [Some(&moved), None] {
        assert_eq!(
            bind(&tip, Some(&current), locator, Some(&evidence)),
            Err(Unbound::Stale)
        );
    }
    let later = admitted(&other());
    for (tip, head) in [(&later, Some(evidence.as_str())), (&tip, None)] {
        assert_eq!(
            bind(tip, Some(&current), Some(&locator), head),
            Err(Unbound::Blocked(LOCAL_TIP_MOVED))
        );
    }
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
