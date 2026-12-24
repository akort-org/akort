use crate::plan_engine::pipelining::UnlockOn;
use std::collections::BTreeMap;

use akort_proto::v1::{MergeQueueState, PlanNodeKind, Verdict};

use super::super::store::{open_move, put_edge_policy, put_mark, put_upstream};
use super::super::{CodeReady, Move, NeedsReconcile, Plan, Proof, ReconcileReason, Upstream};
use super::*;
use crate::AkortDaemon;
use crate::daemon::DaemonConfig;
use crate::plan_engine::review_gates::lane_blockers;
use crate::state::{Attestation, NodeMeta};

#[path = "gate_completion_tests.rs"]
mod completion;

const MISSION: &str = "m";
const LANE: &str = "n";
const UPSTREAM: &str = "p";
const REVISION: u64 = 3;

fn sha(digit: char) -> String {
    digit.to_string().repeat(40)
}

/// C1, F1 and H of the landable lane, and a commit nothing covers.
fn c1() -> String {
    sha('1')
}
fn f1() -> String {
    sha('f')
}
fn head() -> String {
    sha('2')
}
fn other() -> String {
    sha('9')
}

/// Runs `body` in one host transaction of a fresh daemon.
async fn in_tx<R: Send + 'static>(body: impl FnOnce(&mut Tx) -> R + Send + 'static) -> R {
    in_txs(|_| {}, body).await
}

/// Runs `first` and `body` in two consecutive host transactions of a fresh daemon.
async fn in_txs<R: Send + 'static>(
    first: impl FnOnce(&mut Tx) + Send + 'static,
    body: impl FnOnce(&mut Tx) -> R + Send + 'static,
) -> R {
    let dir = std::env::temp_dir().join(format!("akort-gate-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
    let began = daemon
        .host(move |tx| {
            first(tx);
            Ok(())
        })
        .await;
    let result = daemon.host(move |tx| Ok(body(tx))).await;
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
    began.expect("host").expect("first");
    result.expect("host").expect("decide")
}

fn put_node(tx: &mut Tx, id: &str, requires_pr: bool, done: bool) {
    let meta = NodeMeta {
        mission_id: MISSION.to_owned(),
        done,
        ..Default::default()
    };
    tx.internal().nodes.insert(id.to_owned(), meta);
    tx.put(v1::PlanNode {
        id: id.to_owned(),
        kind: Some(PlanNodeKind::Build as i32),
        revision: 1,
        evidence_revision: REVISION,
        requires_pr: Some(requires_pr),
        ..Default::default()
    });
}

fn put_edge(tx: &mut Tx, prerequisite: &str, policy: UnlockOn) {
    let key = format!("{prerequisite}>{LANE}");
    let r#ref = Some(tx.make_ref("edges", &key, 1));
    tx.put(v1::Edge {
        r#ref,
        prerequisite_id: prerequisite.to_owned(),
        dependent_id: LANE.to_owned(),
        ..Default::default()
    });
    put_edge_policy(tx, &key, policy).expect("policy");
}

fn put_contract(tx: &mut Tx, version: u64) {
    let r#ref = Some(tx.make_ref("contracts", &contract_id(MISSION, "api"), version));
    tx.put(v1::Contract {
        r#ref,
        name: "api".to_owned(),
        publisher_node_id: UPSTREAM.to_owned(),
        version,
        mission_id: MISSION.to_owned(),
        ..Default::default()
    });
}

fn put_pr(tx: &mut Tx, id: &str, head_sha: &str, queue: MergeQueueState) {
    let r#ref = Some(tx.make_ref("prs", id, 1));
    tx.put(v1::PullRequest {
        r#ref,
        repo_id: "repo".to_owned(),
        number: id
            .rsplit('-')
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or_default(),
        lane_id: LANE.to_owned(),
        head_sha: head_sha.to_owned(),
        queue_state: Some(queue as i32),
        ..Default::default()
    });
    let r#ref = Some(tx.make_ref("pr_checks", &format!("check-{id}"), 1));
    tx.put(v1::PrCheck {
        r#ref,
        pr_id: id.to_owned(),
        status: Some(v1::CheckStatus::Success as i32),
        head_sha: head_sha.to_owned(),
        ..Default::default()
    });
}

fn mark(tx: &mut Tx, node_id: &str) {
    let mark = CodeReady {
        code_ready: true,
        sha: c1(),
        branch: None,
        final_sha: None,
    };
    put_mark(tx, node_id, mark).expect("mark");
}

fn attest(tx: &mut Tx, node_id: &str, head_sha: &str) {
    let attestation = Attestation {
        head_sha: head_sha.to_owned(),
        passed: Some(true),
        evidence_revision: REVISION,
        ..Default::default()
    };
    edit_meta(tx, node_id, |meta| meta.attestation = Some(attestation));
}

fn edit_meta(tx: &mut Tx, node_id: &str, edit: impl FnOnce(&mut NodeMeta)) {
    tx.internal()
        .nodes
        .modify(node_id, edit)
        .expect("node meta");
}

fn edit_node(tx: &mut Tx, node_id: &str, edit: impl FnOnce(&mut v1::PlanNode)) {
    let mut node = node(tx, node_id);
    edit(&mut node);
    tx.put(node);
}

fn node(tx: &Tx, node_id: &str) -> v1::PlanNode {
    tx.get::<v1::PlanNode>(node_id).cloned().expect("node")
}

fn approve(tx: &mut Tx, node_id: &str, reviewed_sha: &str) {
    edit_node(tx, node_id, |node| {
        node.verdict = Some(Verdict::Approve as i32);
        node.reviewed_sha = Some(reviewed_sha.to_owned());
    });
}

fn settled_dep() -> SpeculativeDep {
    SpeculativeDep {
        base_sha: c1(),
        consumed_contracts: BTreeMap::from([("api".to_owned(), 1)]),
        final_sha: Some(f1()),
        proof: Some(Proof {
            upstream_sha: f1(),
            tip: head(),
        }),
        bump: None,
        state: ReconcileState::Reconciled {
            reconciled_sha: head(),
        },
    }
}

fn edit_dep(tx: &mut Tx, edit: impl FnOnce(&mut SpeculativeDep)) {
    let mut dep = settled_dep();
    edit(&mut dep);
    put_upstream(tx, LANE, UPSTREAM, Upstream::Speculative(dep)).expect("upstream");
}

fn needs() -> NeedsReconcile {
    NeedsReconcile {
        reason: ReconcileReason::Conflict,
        detail: "both edited".to_owned(),
        paths: Vec::new(),
        paths_total: 0,
        bumped_contracts: Vec::new(),
    }
}

/// Lane `n` with one settled dep on the done `p`: everything the gate asks for holds. Rebuilds the same state each call.
fn landable(tx: &mut Tx, requires_pr: bool) {
    put_node(tx, UPSTREAM, false, true);
    put_node(tx, LANE, requires_pr, false);
    put_edge(tx, UPSTREAM, UnlockOn::CodeReady);
    put_contract(tx, 1);
    edit_dep(tx, |_| {});
    attest(tx, LANE, &head());
    approve(tx, LANE, &head());
    if requires_pr {
        put_pr(tx, "pr-a", &head(), MergeQueueState::Queued);
    }
}

/// Reason codes of the whole lane gate, so every case also proves the gate core is wired to `blockers`.
fn reasons(tx: &Tx, node_id: &str) -> Vec<String> {
    let mut out: Vec<String> = lane_blockers(tx.state(), tx.sql, tx.env, node_id, None)
        .expect("lane blockers")
        .into_iter()
        .map(|row| row.reason_code)
        .collect();
    out.sort();
    out
}

/// Breaks one thing in an otherwise landable lane, once without and once with a PR.
async fn broken(edit: impl Fn(&mut Tx) + Clone + Send + 'static) -> [Vec<String>; 2] {
    let run = |requires_pr| {
        let edit = edit.clone();
        in_tx(move |tx| {
            landable(tx, requires_pr);
            assert!(reasons(tx, LANE).is_empty(), "the lane starts landable");
            edit(tx);
            reasons(tx, LANE)
        })
    };
    [run(false).await, run(true).await]
}

#[tokio::test]
async fn code_ready_edge_without_a_disposition_blocks() {
    let missing = broken(|tx| {
        put_node(tx, "p2", false, true);
        put_edge(tx, "p2", UnlockOn::CodeReady);
    })
    .await;
    assert_eq!(missing, [[DISPOSITION_MISSING], [DISPOSITION_MISSING]]);
}

#[tokio::test]
async fn missing_disposition_blocks_a_node_without_any_recorded_dep() {
    in_tx(|tx| {
        put_node(tx, UPSTREAM, false, true);
        put_node(tx, LANE, false, false);
        put_edge(tx, UPSTREAM, UnlockOn::CodeReady);
        assert_eq!(reasons(tx, LANE), [DISPOSITION_MISSING]);
        put_upstream(tx, LANE, UPSTREAM, Upstream::AfterDone).expect("upstream");
        assert!(reasons(tx, LANE).is_empty(), "AfterDone owes nothing");
    })
    .await;
}

#[tokio::test]
async fn verified_and_compacted_edges_need_no_disposition() {
    let quiet = broken(|tx| {
        put_node(tx, "p2", false, true);
        put_edge(tx, "p2", UnlockOn::Verified);
        put_edge(tx, "compacted", UnlockOn::CodeReady);
    })
    .await;
    assert_eq!(quiet, [[""; 0], [""; 0]]);
}

#[tokio::test]
async fn open_move_blocks() {
    in_tx(|tx| {
        landable(tx, false);
        let record = Move {
            repo_root: "/repo".to_owned(),
            worktree_path: "/repo-lane".to_owned(),
            branch: "lane".to_owned(),
            old_tip: head(),
            new_tip: other(),
            plan: Plan {
                updates: Vec::new(),
                baseline: None,
            },
            intent: None,
        };
        open_move(tx, LANE, record).expect("open move");
        assert_eq!(reasons(tx, LANE), [MOVE_IN_PROGRESS]);
    })
    .await;
}

#[tokio::test]
async fn needs_reconcile_blocks() {
    let blocked = broken(|tx| {
        edit_dep(tx, |dep| {
            dep.state = ReconcileState::NeedsReconcile(needs())
        })
    })
    .await;
    assert_eq!(blocked, [[NEEDS_RECONCILE], [NEEDS_RECONCILE]]);
}

#[tokio::test]
async fn known_final_that_is_not_settled_blocks() {
    let pending = broken(|tx| edit_dep(tx, |dep| dep.state = ReconcileState::None)).await;
    assert_eq!(pending, [[RECONCILE_PENDING], [RECONCILE_PENDING]]);
}

#[tokio::test]
async fn unfinished_prerequisite_blocks_as_prerequisite_unmet_only() {
    let unmet = broken(|tx| {
        edit_meta(tx, UPSTREAM, |meta| meta.done = false);
        edit_dep(tx, |dep| {
            dep.state = ReconcileState::None;
            dep.final_sha = None;
        });
    })
    .await;
    assert_eq!(unmet, [["prerequisite_unmet"], ["prerequisite_unmet"]]);
}

#[tokio::test]
async fn unsettled_dep_never_passes_silently() {
    let done_without_final = broken(|tx| {
        edit_dep(tx, |dep| {
            dep.state = ReconcileState::None;
            dep.final_sha = None;
        });
    })
    .await;
    assert_eq!(
        done_without_final,
        [[RECONCILE_PENDING], [RECONCILE_PENDING]]
    );
    let edge_gone = broken(|tx| {
        edit_meta(tx, UPSTREAM, |meta| meta.done = false);
        tx.remove::<v1::Edge>(&format!("{UPSTREAM}>{LANE}"));
        edit_dep(tx, |dep| {
            dep.state = ReconcileState::None;
            dep.final_sha = None;
        });
    })
    .await;
    assert_eq!(edge_gone, [[RECONCILE_PENDING], [RECONCILE_PENDING]]);
}

#[tokio::test]
async fn live_bump_blocks_in_every_state() {
    in_tx(|tx| {
        let states = [
            (settled_dep().state, None),
            (ReconcileState::None, Some(RECONCILE_PENDING)),
            (
                ReconcileState::NeedsReconcile(needs()),
                Some(NEEDS_RECONCILE),
            ),
        ];
        for (state, also) in states {
            landable(tx, false);
            edit_dep(tx, |dep| dep.state = state);
            put_contract(tx, 2);
            let mut expected = vec![CONTRACT_BUMPED];
            expected.extend(also);
            expected.sort_unstable();
            assert_eq!(reasons(tx, LANE), expected);
        }
        landable(tx, false);
        put_contract(tx, 2);
        assert_eq!(
            live_bumps(tx.state(), LANE, &settled_dep()),
            [ContractBump {
                name: "api".to_owned(),
                consumed: 1,
                published: 2,
            }]
        );
        edit_dep(tx, |dep| {
            dep.consumed_contracts.insert("api".to_owned(), 2);
        });
        assert!(
            reasons(tx, LANE).is_empty(),
            "an acknowledged version is no bump"
        );
    })
    .await;
}

#[tokio::test]
async fn settled_dep_without_a_proof_of_f1_at_h_blocks() {
    let proofs = [
        None,
        Some(Proof {
            upstream_sha: c1(),
            tip: head(),
        }),
        Some(Proof {
            upstream_sha: f1(),
            tip: other(),
        }),
    ];
    for proof in proofs {
        let unproven = broken(move |tx| edit_dep(tx, |dep| dep.proof = proof.clone())).await;
        assert_eq!(unproven, [[LINEAGE_UNPROVEN], [LINEAGE_UNPROVEN]]);
    }
    let clean = broken(|tx| {
        edit_dep(tx, |dep| {
            dep.final_sha = Some(c1());
            dep.state = ReconcileState::Clean;
        });
    })
    .await;
    assert_eq!(clean, [[LINEAGE_UNPROVEN], [LINEAGE_UNPROVEN]]);
}

#[tokio::test]
async fn evidence_moved_to_a_commit_without_a_proof_blocks() {
    in_tx(|tx| {
        for requires_pr in [false, true] {
            landable(tx, requires_pr);
            attest(tx, LANE, &other());
            approve(tx, LANE, &other());
            if requires_pr {
                put_pr(tx, "pr-a", &other(), MergeQueueState::Queued);
            }
            assert_eq!(reasons(tx, LANE), [LINEAGE_UNPROVEN]);
        }
    })
    .await;
}

#[tokio::test]
async fn attestation_from_an_older_evidence_revision_blocks() {
    let stale = broken(|tx| edit_node(tx, LANE, |node| node.evidence_revision += 1)).await;
    assert_eq!(stale, [[VERIFICATION_MISSING], [VERIFICATION_MISSING]]);
}

#[tokio::test]
async fn pr_less_lane_without_a_passing_attestation_has_no_evidence_head() {
    in_tx(|tx| {
        for passed in [None, Some(false)] {
            landable(tx, false);
            edit_meta(tx, LANE, |meta| {
                meta.attestation.as_mut().expect("attestation").passed = passed;
            });
            assert_eq!(evidence_head(tx.state(), &node(tx, LANE)), None);
            assert_eq!(
                reasons(tx, LANE),
                [
                    REVIEW_MISSING_OR_STALE,
                    LINEAGE_UNPROVEN,
                    VERIFICATION_MISSING
                ]
            );
        }
    })
    .await;
}

#[tokio::test]
async fn lane_needs_an_approve_at_h() {
    let edits: [fn(&mut v1::PlanNode); 3] = [
        |node| node.verdict = None,
        |node| node.verdict = Some(Verdict::RequestChanges as i32),
        |node| node.reviewed_sha = Some(other()),
    ];
    for edit in edits {
        let unapproved = broken(move |tx| edit_node(tx, LANE, edit)).await;
        assert_eq!(
            unapproved,
            [[REVIEW_MISSING_OR_STALE], [REVIEW_MISSING_OR_STALE]]
        );
    }
}

#[tokio::test]
async fn marked_pr_less_node_needs_an_attestation_and_no_foreign_verdict() {
    in_tx(|tx| {
        put_node(tx, UPSTREAM, false, false);
        mark(tx, UPSTREAM);
        assert_eq!(reasons(tx, UPSTREAM), [VERIFICATION_MISSING]);
        attest(tx, UPSTREAM, &head());
        assert!(reasons(tx, UPSTREAM).is_empty(), "no verdict is required");
        approve(tx, UPSTREAM, &other());
        assert_eq!(reasons(tx, UPSTREAM), [REVIEW_MISSING_OR_STALE]);
        approve(tx, UPSTREAM, &head());
        assert!(reasons(tx, UPSTREAM).is_empty());
    })
    .await;
}
