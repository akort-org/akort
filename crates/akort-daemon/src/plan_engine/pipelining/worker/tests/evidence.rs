//! Which evidence a settle in place keeps, and the baseline it leaves behind.

use super::*;

/// The lane merges F1 by hand and is verified and approved at the merge.
async fn merged_by_hand(adopted: bool) -> (Lane, String) {
    let lane = Lane::disjoint().await;
    lane.git(&["merge", "-q", "-m", "by hand", &lane.f1]);
    let (head, c1, f1) = (lane.clean_tip(), lane.c1.clone(), lane.f1.clone());
    let at = head.clone();
    lane.tx(move |tx| {
        // An adopted lane can only be verified against its adoption.
        approve_against(tx, &at, if adopted { &c1 } else { &f1 })?;
        if adopted {
            adopt(tx, &c1)?;
        }
        Ok(())
    })
    .await;
    (lane, head)
}

#[tokio::test]
async fn evidence_at_the_settled_head_is_kept() {
    let (lane, head) = merged_by_hand(false).await;
    let before = lane.node();
    lane.ask(None).await;
    lane.drain().await;
    lane.assert_settled_at(&head);
    assert_eq!(lane.baseline().map(|b| b.sha), Some(lane.f1.clone()));
    assert_eq!(lane.attested(), Some(head.clone()));
    let node = lane.node();
    assert_eq!(node.reviewed_sha, Some(head));
    assert_eq!(node.evidence_revision, before.evidence_revision);
    assert_eq!(node.revision, before.revision + 1);
}

#[tokio::test]
async fn a_new_baseline_of_an_adopted_lane_retires_its_attestation_at_the_same_head() {
    let (lane, head) = merged_by_hand(true).await;
    let before = lane.node();
    lane.ask(None).await;
    lane.drain().await;
    lane.assert_settled_at(&head);
    assert_eq!(lane.baseline().map(|b| b.sha), Some(lane.f1.clone()));
    assert_eq!(lane.attested(), None);
    let node = lane.node();
    assert_eq!(node.evidence_revision, before.evidence_revision + 1);
    assert_eq!(node.reviewed_sha, Some(head.clone()), "the verdict stays");

    // Verified again against the new baseline, a further run has nothing to retire.
    let (at, f1) = (head.clone(), lane.f1.clone());
    lane.tx(move |tx| approve_against(tx, &at, &f1)).await;
    lane.ask(None).await;
    lane.drain().await;
    assert_eq!(lane.attested(), Some(head));
}

#[tokio::test]
async fn an_unchanged_upstream_is_clean_without_a_move() {
    let lane = Lane::with(&[("n.txt", "n\n")], &[]).await;
    lane.ask(None).await;
    lane.drain().await;
    assert_eq!(lane.dep(P).state, ReconcileState::Clean);
    assert_eq!(lane.dep(P).proof, proof(&lane.c1, &lane.c2));
    assert_eq!(lane.clean_tip(), lane.c2);
    assert_eq!(lane.attested(), Some(lane.c2.clone()));
}

#[tokio::test]
async fn new_conflict_paths_in_the_baseline_retire_the_attestation() {
    let (lane, head) = merged_by_hand(false).await;
    let (c1, f1, at) = (lane.c1.clone(), lane.f1.clone(), head.clone());
    let conflicts = lane
        .tx(move |tx| {
            let facts = claim::gather(tx, N, None)?.facts;
            let baseline = |sha: &str, paths: &[&str]| ReconcileBaseline {
                sha: sha.to_owned(),
                conflicts: paths.iter().map(|path| path.to_string()).collect(),
            };
            let mut kept = Vec::new();
            for next in [
                baseline(&c1, &[]),
                baseline(&f1, &["a"]),
                baseline(&c1, &["a"]),
            ] {
                approve_against(tx, &at, &next.sha)?;
                let settlement = settle::Settlement {
                    tip: Some(at.clone()),
                    moved: false,
                    plan: super::super::super::Plan {
                        updates: Vec::new(),
                        baseline: Some(super::super::super::BaselineChange::Set(next)),
                    },
                    observations: BTreeMap::new(),
                };
                settle::apply(tx, &facts, settlement)?;
                kept.push(tx.internal_ref().nodes[N].attestation.is_some());
            }
            Ok(kept)
        })
        .await;
    assert_eq!(conflicts, [true, false, true]);
}

#[tokio::test]
async fn baseline_refs_of_finished_nodes_are_pruned() {
    let lane = Lane::disjoint().await;
    let refs = ["for-each-ref", "--format=%(refname)", "refs/akort/"];
    for name in ["finished", "unfinished"] {
        let name = format!("refs/akort/baseline/{name}");
        lane.git(&["update-ref", &name, &lane.c1]);
    }
    lane.ask(None).await;
    lane.drain().await;
    let left = lane.git(&refs);
    assert_eq!(left.lines().count(), 1, "{left}");
    assert_eq!(lane.git(&["rev-parse", &left]), lane.f1);
}
