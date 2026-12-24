//! A node judged at its local tip while a linked PR sits at another commit, and tips that could not be read.

use super::*;
use crate::plan_engine::pipelining::ReconcileBaseline;
use crate::plan_engine::pipelining::UnlockOn;
use crate::plan_engine::pipelining::store::put_baseline;
use crate::plan_engine::review_gates::lane_gate;
use crate::plan_engine::verify::settle_attempt;

/// PR-less node `n` with a merged PR at `other()`; marked on branch `lane` when `marked`, in the bound `/repo`.
fn seam(tx: &mut Tx, marked: bool) {
    put_node(tx, LANE, false, false);
    put_pr(tx, "pr-248", &other(), MergeQueueState::Merged);
    tx.put(v1::Mission {
        r#ref: Some(tx.make_ref("missions", MISSION, 1)),
        project_id: "project".to_owned(),
        ..Default::default()
    });
    let bind = "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at)
                VALUES ('project', '/repo', 'now')";
    tx.sql.execute(bind, []).expect("bind");
    if marked {
        let mark = CodeReady {
            code_ready: true,
            sha: c1(),
            branch: Some("lane".to_owned()),
            final_sha: None,
        };
        put_mark(tx, LANE, mark).expect("mark");
    }
}

/// The queued attempt is visible only to a later transaction than the one that minted it.
fn settle(tx: &mut Tx) {
    let attempt = tx.internal_ref().nodes[LANE].attestation.clone();
    let attempt = attempt.expect("minted").attempt_id;
    settle_attempt(tx, LANE, &attempt, true).expect("settles");
}

/// Whether a stage check of the lane takes its settled attempt as verification evidence.
fn stage_takes_the_attempt(tx: &Tx) -> Result<(), Rejection> {
    let check = v1::StageCheck {
        expected_kind: "verification".to_owned(),
        ..Default::default()
    };
    let stage = v1::Stage {
        owner: Some(tx.make_ref("plan_nodes", LANE, 1)),
        ..Default::default()
    };
    let attempt = tx.internal_ref().nodes[LANE].attestation.as_ref();
    let evidence = tx.make_ref("attestations", &attempt.expect("minted").attempt_id, 1);
    crate::mission::control::bind_evidence(tx, &check, &stage, &evidence)
}

pub(super) fn witnessed(at: &str) -> v1::MarkDoneRequest {
    let record = v1::RedBeforeGreen {
        test_command: "cargo test".to_owned(),
        red_at_sha: c1(),
        red_exit_code: 101,
        red_output_digest: "red".to_owned(),
        green_at_sha: at.to_owned(),
        green_output_digest: "green".to_owned(),
        ..Default::default()
    };
    v1::MarkDoneRequest {
        attestation: Some(v1::LaneAttestation {
            head_sha: at.to_owned(),
            red_before_green: Some(record),
            ..Default::default()
        }),
        ..mark_done_request(LANE)
    }
}

fn gate_head(tx: &Tx) -> String {
    let target = v1::Target {
        node_id: Some(LANE.to_owned()),
        ..Default::default()
    };
    let gate = lane_gate(tx.state(), tx.sql, tx.env, &target).expect("gate");
    gate.expect("lane").head_sha
}

#[tokio::test]
async fn a_linked_pr_does_not_bind_a_node_judged_at_its_local_tip() {
    let mint = |tx: &mut Tx| {
        seam(tx, true);
        verify_at(tx, head()).expect("the local tip verifies");
    };
    in_txs(mint, |tx| {
        settle(tx);
        assert_eq!(evidence_head(tx.state(), &node(tx, LANE)), Some(&*head()));
        assert_eq!(gate_head(tx), head());
        assert!(stage_takes_the_attempt(tx).is_ok());
        let foreign = mark_done_admitted(tx, &witnessed(&other()), admitted(&head()));
        let foreign = foreign.expect_err("the witness names the PR head");
        assert_eq!(foreign.code(), Some(IssueCode::InvalidArgument));
        assert!(!is_done(tx, LANE));
        let done = mark_done_admitted(tx, &witnessed(&head()), admitted(&head()));
        assert!(done.is_ok(), "{done:?}");
        assert!(is_done(tx, LANE));
        let mark = tx.internal_ref().pipelining.mark(LANE).cloned();
        assert_eq!(mark.expect("mark").final_sha, Some(head()));
    })
    .await;
}

#[tokio::test]
async fn ordinary_nodes_stay_bound_to_the_linked_pr_head() {
    let mint = |tx: &mut Tx| {
        seam(tx, false);
        let off = verify_at(tx, head()).expect_err("not the PR head");
        assert_eq!(off.code(), Some(IssueCode::StaleTurn));
        verify_at(tx, other()).expect("the PR head verifies");
    };
    in_txs(mint, |tx| {
        settle(tx);
        assert_eq!(gate_head(tx), other());
        assert!(stage_takes_the_attempt(tx).is_ok());
        put_pr(tx, "pr-248", &head(), MergeQueueState::Merged);
        let moved = stage_takes_the_attempt(tx).expect_err("the PR head moved on");
        assert_eq!(moved.code(), Some(IssueCode::StaleTurn));
        put_pr(tx, "pr-248", &other(), MergeQueueState::Merged);
        let off = mark_done(tx, &witnessed(&head())).expect_err("not the PR head");
        assert_eq!(off.code(), Some(IssueCode::InvalidArgument));
        assert!(mark_done(tx, &witnessed(&other())).is_ok());
    })
    .await;
    in_tx(|tx| {
        seam(tx, true);
        edit_node(tx, LANE, |node| node.requires_pr = Some(true));
        let off = verify_at(tx, head()).expect_err("a PR node completes on the forge head");
        assert_eq!(off.code(), Some(IssueCode::StaleTurn));
    })
    .await;
}

#[test]
fn a_failed_read_blocks_only_where_the_lane_still_lives() {
    let (current, locator) = (repo(), Locator::Branch("lane".to_owned()));
    let moved = Locator::Worktree(PathBuf::from("/lane"));
    let rebound = RepoBinding {
        repo_root: PathBuf::from("/clone"),
        ..repo()
    };
    let blocked = Err(Unbound::Blocked(LOCAL_TIP_UNRESOLVED));
    let cases = [
        (Some(&current), Some(&locator), blocked),
        (Some(&rebound), Some(&locator), Err(Unbound::Stale)),
        (None, Some(&locator), Err(Unbound::Stale)),
        (Some(&current), Some(&moved), Err(Unbound::Stale)),
        (Some(&current), None, Err(Unbound::Stale)),
    ];
    let failed = failed_read(Some(repo()), Some(locator.clone()));
    for (repo, locator, expected) in cases {
        assert_eq!(bind_tip(&failed, repo, locator, Some(&head())), expected);
    }
    let unlocated = failed_read(Some(repo()), None);
    let (now, evidence) = (Some(&current), head());
    let still = bind_tip(&unlocated, now, None, Some(&evidence));
    assert_eq!(still, Err(Unbound::Blocked(LOCAL_TIP_UNRESOLVED)));
    let since = bind_tip(&unlocated, now, Some(&locator), Some(&evidence));
    assert_eq!(since, Err(Unbound::Stale), "located since the read");
}

#[tokio::test]
async fn evidence_measured_against_its_own_head_never_lands_an_obliged_lane() {
    let measured_from = |tx: &mut Tx, baseline: String| {
        edit_meta(tx, LANE, |meta| {
            let attestation = meta.attestation.as_mut().expect("attested");
            attestation.baseline_id = baseline;
        });
    };
    in_tx(move |tx| {
        for requires_pr in [false, true] {
            landable(tx, requires_pr);
            measured_from(tx, f1());
            assert_eq!(reasons(tx, LANE), [""; 0]);
            measured_from(tx, head());
            assert_eq!(reasons(tx, LANE), [VERIFICATION_MISSING]);
        }
    })
    .await;
    in_tx(move |tx| {
        landable(tx, false);
        measured_from(tx, head());
        let computed = ReconcileBaseline {
            sha: head(),
            conflicts: Vec::new(),
        };
        put_baseline(tx, LANE, computed).expect("baseline");
        assert_eq!(reasons(tx, LANE), [""; 0], "a lane without own commits");
    })
    .await;
    in_tx(move |tx| {
        landable(tx, false);
        measured_from(tx, head());
        put_edge(tx, UPSTREAM, UnlockOn::Verified);
        let folded = std::collections::BTreeSet::from([UPSTREAM.to_owned()]);
        crate::plan_engine::pipelining::store::remove_nodes(tx, &folded).expect("remove");
        assert_eq!(reasons(tx, LANE), [""; 0], "an ordinary lane, as today");
    })
    .await;
}
