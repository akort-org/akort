//! Contract bumps across a run: what is recorded, and which acknowledgements are stored.

use super::super::super::{Basis, BumpObservation, ContractBump, DepUpdate, Plan};
use super::*;
use crate::plan_engine::contracts::contract_id;

pub(super) fn bump(consumed: u64, published: u64) -> Vec<ContractBump> {
    vec![ContractBump {
        name: "api".to_owned(),
        consumed,
        published,
    }]
}

pub(super) fn publish(tx: &mut Tx, version: u64) {
    let id = contract_id(MISSION, "api");
    tx.put(v1::Contract {
        r#ref: Some(tx.make_ref("contracts", &id, version)),
        name: "api".to_owned(),
        publisher_node_id: P.to_owned(),
        version,
        mission_id: MISSION.to_owned(),
        ..Default::default()
    });
}

/// The lane was written against v1 and `version` is published.
async fn bumped(version: u64) -> Lane {
    let lane = Lane::disjoint().await;
    let mut dep = lane.dep(P);
    dep.consumed_contracts = BTreeMap::from([("api".to_owned(), 1)]);
    lane.tx(move |tx| {
        store::put_upstream(tx, N, P, Upstream::Speculative(dep))?;
        publish(tx, version);
        Ok(())
    })
    .await;
    lane
}

pub(super) fn request(tip: &str, bumps: Vec<ContractBump>) -> Option<ExplicitRequest> {
    Some(ExplicitRequest {
        tip: Some(tip.to_owned()),
        bumps: BTreeMap::from([(P.to_owned(), bumps)]),
    })
}

#[tokio::test]
async fn an_acknowledgement_is_stored_and_drops_evidence_elsewhere_in_every_state() {
    let refused = ReconcileState::NeedsReconcile(NeedsReconcile {
        reason: ReconcileReason::Conflict,
        detail: "conflict".to_owned(),
        paths: vec!["p.txt".to_owned()],
        paths_total: 1,
        bumped_contracts: Vec::new(),
    });
    for state in [ReconcileState::None, refused] {
        let lane = bumped(2).await;
        let mut dep = lane.dep(P);
        let answered = BumpObservation {
            bumps: bump(1, 2),
            observed_tip: lane.c1.clone(),
        };
        dep.bump = Some(answered.clone());
        let tip = lane.repo.commit(&lane.tree, &[]);
        let versions = BTreeMap::from([("api".to_owned(), 2)]);
        let update = DepUpdate {
            prerequisite_id: P.to_owned(),
            basis: Basis {
                locator: None,
                base_sha: lane.c1.clone(),
                final_sha: None,
                adopted_at: None,
                baseline: None,
            },
            state: state.clone(),
            proof: proof(&lane.c1, &tip),
            acknowledged: Some(answered),
        };
        let at = tip.clone();
        lane.tx(move |tx| {
            store::put_upstream(tx, N, P, Upstream::Speculative(dep))?;
            let facts = claim::gather(tx, N, None)?.facts;
            let settlement = settle::Settlement {
                tip: Some(at),
                moved: false,
                plan: Plan {
                    updates: vec![update],
                    baseline: None,
                },
                observations: BTreeMap::new(),
            };
            settle::apply(tx, &facts, settlement)
        })
        .await;
        let dep = lane.dep(P);
        assert_eq!((dep.state, dep.bump), (state, None));
        assert_eq!(dep.consumed_contracts, versions);
        assert_eq!(dep.proof, proof(&lane.c1, &tip));
        assert_eq!((lane.attested(), lane.node().verdict), (None, None));
    }
}

#[tokio::test]
async fn only_an_explicit_run_on_a_new_commit_acknowledges() {
    let lane = bumped(2).await;
    lane.ask(None).await;
    lane.drain().await;
    let observed = BumpObservation {
        bumps: bump(1, 2),
        observed_tip: lane.c2.clone(),
    };
    assert_eq!(lane.refusal().reason, ReconcileReason::ContractBumped);
    assert_eq!(lane.dep(P).bump, Some(observed.clone()));
    assert_eq!(lane.clean_tip(), lane.c2, "a bump forbids any move");

    let adapted = lane.repo.commit(&lane.tree, &[]);
    lane.ask(None).await;
    lane.ask(request(&lane.c2, bump(1, 2))).await;
    lane.drain().await;
    let record = lane.refusal();
    assert_eq!(record.reason, ReconcileReason::ContractBumped);
    assert!(record.detail.contains(&adapted), "{}", record.detail);
    assert!(record.detail.contains(&lane.c2), "{}", record.detail);
    assert_eq!(lane.dep(P).bump, Some(observed));

    lane.ask(request(&adapted, bump(1, 2))).await;
    lane.drain().await;
    let tip = lane.clean_tip();
    lane.assert_settled_at(&tip);
    let dep = lane.dep(P);
    assert_eq!((dep.consumed_contracts["api"], dep.bump), (2, None));
}

#[tokio::test]
async fn a_bump_published_before_the_settle_is_recorded_with_the_move() {
    for crash in [false, true] {
        let mut lane = bumped(1).await;
        lane.ask(None).await;
        lane.run(StopAt::RefMoved).await;
        lane.tx(|tx| {
            publish(tx, 2);
            Ok(())
        })
        .await;
        if crash {
            lane.restart();
        }
        lane.recover().await;
        let tip = lane.clean_tip();
        assert_eq!((lane.merges(), lane.open_move()), (1, None));
        assert_eq!(lane.refusal().reason, ReconcileReason::ContractBumped);
        let dep = lane.dep(P);
        assert_eq!(dep.proof, proof(&lane.f1, &tip));
        let observed = BumpObservation {
            bumps: bump(1, 2),
            observed_tip: tip,
        };
        assert_eq!(dep.bump, Some(observed.clone()));
        assert_eq!((lane.attested(), dep.consumed_contracts["api"]), (None, 1));
        lane.drain().await;
        assert_eq!(lane.dep(P).bump, Some(observed));
        assert_eq!(lane.merges(), 1);
    }
}

#[tokio::test]
async fn an_acknowledgement_overtaken_while_planning_keeps_the_newer_bump() {
    for republished in [false, true] {
        let lane = bumped(2).await;
        lane.ask(None).await;
        lane.drain().await;
        let adapted = lane.repo.commit(&lane.tree, &[]);
        lane.ask(request(&adapted, bump(1, 2))).await;
        let claim = Arc::new(lane.tx(claim::next).await.expect("claimed"));
        let draft = plan::draft(&lane.daemon, &claim.seen.facts).await;
        if republished {
            lane.tx(|tx| {
                publish(tx, 3);
                Ok(())
            })
            .await;
        } else {
            lane.git(&["reset", "-q", "--hard", &lane.c2]);
        }
        let draft = draft.expect("draft");
        let carried = carry_out(&lane.daemon, &claim, draft, StopAt::Settled);
        within(carried).await.expect("carried out");
        assert_eq!(lane.dep(P).consumed_contracts["api"], 1);
        lane.drain().await;
        let record = lane.refusal();
        assert_eq!(record.reason, ReconcileReason::ContractBumped);
        assert!(record.detail.contains("overtaken"), "{}", record.detail);
        assert_eq!(lane.dep(P).consumed_contracts["api"], 1);
        assert_eq!(lane.merges(), 0);
    }
}

/// The bump to v2 was observed at C2, and the lane then committed its adaptation.
pub(super) async fn adapted() -> (Lane, String) {
    let lane = bumped(2).await;
    lane.ask(None).await;
    lane.drain().await;
    let adapted = lane.repo.commit(&lane.tree, &[]);
    (lane, adapted)
}

#[tokio::test]
async fn an_acknowledgement_overtaken_after_the_journal_is_not_applied() {
    for crash in [false, true] {
        let (mut lane, adapted) = adapted().await;
        lane.ask(request(&adapted, bump(1, 2))).await;
        let claim = claimed(&lane).await;
        let draft = within(plan::draft(&lane.daemon, &claim.seen.facts)).await;
        let next = draft.expect("draft").confirm(&lane.daemon, &claim).await;
        let Next::Move { git, record } = next else {
            panic!("expected a move");
        };
        let run = moves::run(&lane.daemon, &claim, &git, record.clone(), StopAt::RefMoved);
        within(run).await.expect("moved");
        lane.tx(|tx| {
            publish(tx, 3);
            Ok(())
        })
        .await;
        if crash {
            lane.restart();
            lane.recover().await;
        } else {
            let closed = moves::land_and_close(&lane.daemon, &claim, &git, record, None);
            within(closed).await.expect("closed");
        }
        let tip = lane.clean_tip();
        for drained in [false, true] {
            if drained {
                lane.drain().await;
            }
            let dep = lane.dep(P);
            assert_eq!(dep.consumed_contracts["api"], 1, "crash: {crash}");
            let observed = BumpObservation {
                bumps: bump(1, 3),
                observed_tip: tip.clone(),
            };
            assert_eq!(dep.bump, Some(observed));
            assert_eq!(lane.refusal().bumped_contracts, bump(1, 3));
            assert_eq!((lane.merges(), lane.attested()), (1, None));
        }
    }
}

#[tokio::test]
async fn a_worktree_that_gets_dirty_after_planning_acknowledges_nothing() {
    let (lane, _) = adapted().await;
    lane.git(&["merge", "-q", "--no-edit", &lane.f1]);
    let tip = lane.clean_tip();
    lane.ask(request(&tip, bump(1, 2))).await;
    let claim = claimed(&lane).await;
    let draft = within(plan::draft(&lane.daemon, &claim.seen.facts)).await;
    std::fs::write(lane.tree.join("stray.txt"), "x\n").expect("write");
    let carried = carry_out(&lane.daemon, &claim, draft.expect("draft"), StopAt::Settled);
    within(carried).await.expect("carried out");
    assert_eq!(lane.dep(P).consumed_contracts["api"], 1);
    lane.drain().await;
    assert_eq!(lane.refusal().paths, ["stray.txt"]);
    assert_eq!(lane.dep(P).consumed_contracts["api"], 1);

    std::fs::remove_file(lane.tree.join("stray.txt")).expect("remove");
    lane.ask(request(&tip, bump(1, 2))).await;
    lane.drain().await;
    assert_eq!(lane.dep(P).consumed_contracts["api"], 2);
    lane.assert_settled_at(&tip);
}

#[tokio::test]
async fn a_reset_during_the_last_look_at_the_files_acknowledges_nothing() {
    let (lane, _) = adapted().await;
    lane.git(&["merge", "-q", "--no-edit", &lane.f1]);
    let tip = lane.clean_tip();
    lane.ask(request(&tip, bump(1, 2))).await;
    let claim = claimed(&lane).await;
    let draft = within(plan::draft(&lane.daemon, &claim.seen.facts)).await;
    let draft = draft.expect("draft");
    draft.after_status(lane.resetting_to(&lane.c2));
    let carried = carry_out(&lane.daemon, &claim, draft, StopAt::Settled);
    within(carried).await.expect("carried out");
    assert_eq!(lane.clean_tip(), lane.c2, "the reset happened");
    assert_eq!(lane.dep(P).consumed_contracts["api"], 1);
    lane.drain().await;
    assert_eq!(lane.refusal().reason, ReconcileReason::ContractBumped);
    assert_eq!(lane.dep(P).consumed_contracts["api"], 1);
}
