//! Reconcile triggers and the evidence each event carries forward or drops.

use akort_proto::v1;

use super::launch::{self, LaunchKind};
use super::{
    ExplicitRequest, Intent, RECONCILE_KIND, ReconcileState, SpeculativeDep, Upstream, gate, store,
    wake,
};
use crate::error::{Rejection, gate_blocked};
use crate::plan_engine::{contracts, live_node, review_gates, verify};
use crate::state::{Attestation, DaemonState};
use crate::storage::Tx;

/// Returns the intent key.
#[doc(hidden)]
pub fn enqueue(tx: &mut Tx, node_id: &str, explicit: Option<ExplicitRequest>) -> String {
    let key = format!("reconcile:{node_id}:{}", tx.next_id("reconcile"));
    let payload =
        serde_json::to_vec(&Intent { explicit }).expect("string-keyed intent always serializes");
    tx.enqueue(
        key.clone(),
        RECONCILE_KIND,
        ("plan_nodes", node_id),
        payload,
    );
    wake::wake();
    key
}

fn attestation<'a>(state: &'a DaemonState, node_id: &str) -> Option<&'a Attestation> {
    state.internal.nodes.get(node_id)?.attestation.as_ref()
}

/// Records F1 once and settles every dependent proven to contain an unchanged C1 whose baseline it cannot change; the others wait for a run.
#[doc(hidden)]
pub fn on_done(tx: &mut Tx, node_id: &str, final_sha: Option<&str>) -> Result<(), Rejection> {
    let pipelining = &tx.internal_ref().pipelining;
    let mark = pipelining.mark(node_id).cloned();
    let open: Vec<(String, SpeculativeDep)> = pipelining
        .dependents_of(node_id)
        .into_iter()
        .filter(|(_, dep)| dep.final_sha.is_none())
        .map(|(id, dep)| (id.to_owned(), dep.clone()))
        .collect();
    if mark.is_none() && open.is_empty() {
        return Ok(());
    }
    let recorded = mark.as_ref().and_then(|mark| mark.final_sha.clone());
    let Some(f1) = recorded.as_deref().or(final_sha).map(str::to_owned) else {
        tracing::error!(node = %node_id, "a code-ready node cannot be done without its final sha");
        return Err(gate_blocked(
            tx.make_ref("local_tip_unresolved", node_id, 0),
            1,
        ));
    };
    if let Some(other) = final_sha.filter(|sha| *sha != f1) {
        tracing::warn!(node = %node_id, recorded = %f1, ignored = %other, "the final sha was already recorded; keeping it");
    }
    if let Some(mut mark) = mark.filter(|mark| mark.final_sha.is_none()) {
        mark.final_sha = Some(f1.clone());
        store::put_mark(tx, node_id, mark)?;
    }
    for (dependent, mut dep) in open {
        let unchanged =
            f1 == dep.base_sha && gate::live_bumps(tx.state(), &dependent, &dep).is_empty();
        let proven = dep
            .proof
            .as_ref()
            .is_some_and(|proof| proof.upstream_sha == dep.base_sha);
        let adopted = verify::enforced_baseline(tx, &dependent)?.is_some();
        let clean = unchanged && proven && !adopted;
        dep.final_sha = Some(f1.clone());
        dep.state = if clean {
            ReconcileState::Clean
        } else {
            ReconcileState::None
        };
        store::put_upstream(tx, &dependent, node_id, Upstream::Speculative(dep))?;
        // An unchanged upstream is proven by the lane's own next attestation, so only a lane that already has one needs a run.
        let started = attestation(tx.state(), &dependent).is_some()
            || tx.internal_ref().pipelining.mark(&dependent).is_some();
        if !clean && (!unchanged || started || adopted) {
            enqueue(tx, &dependent, None);
        }
    }
    Ok(())
}

/// Call after a passing attestation is stored: a dep not yet proven at its head, or final but unsettled, needs a run.
pub(crate) fn on_attested(tx: &mut Tx, node_id: &str) -> Result<(), Rejection> {
    launch::record(tx, node_id, LaunchKind::Late)?;
    let state = tx.state();
    let owes_a_run = attestation(state, node_id)
        .filter(|attestation| attestation.passed == Some(true))
        .is_some_and(|attestation| {
            state.internal.pipelining.deps_of(node_id).any(|(_, dep)| {
                let unproven = dep
                    .proof
                    .as_ref()
                    .is_none_or(|proof| proof.tip != attestation.head_sha);
                unproven || (dep.final_sha.is_some() && !dep.state.settled())
            })
        });
    if owes_a_run {
        enqueue(tx, node_id, None);
    }
    Ok(())
}

/// Call after the adoption is stored: every finished upstream must settle again, into the baseline it enforces.
pub(crate) fn on_adopted(tx: &mut Tx, node_id: &str) -> Result<(), Rejection> {
    let finished: Vec<(String, SpeculativeDep)> = tx
        .internal_ref()
        .pipelining
        .deps_of(node_id)
        .filter(|(_, dep)| dep.final_sha.is_some())
        .map(|(id, dep)| (id.to_owned(), dep.clone()))
        .collect();
    launch::record(tx, node_id, LaunchKind::Late)?;
    drop_foreign_baseline(tx, node_id)?;
    if finished.is_empty() {
        return Ok(());
    }
    for (prerequisite_id, dep) in finished {
        if !dep.state.settled() {
            continue;
        }
        let state = ReconcileState::None;
        let open = Upstream::Speculative(SpeculativeDep { state, ..dep });
        store::put_upstream(tx, node_id, &prerequisite_id, open)?;
    }
    enqueue(tx, node_id, None);
    Ok(())
}

/// Call once the adoption is cleared: evidence measured under its baseline is not evidence for the ordinary lane.
pub(crate) fn on_adoption_ended(tx: &mut Tx, node_id: &str) -> Result<(), Rejection> {
    let state = tx.state();
    if gate::has_obligations(state, node_id) && attestation(state, node_id).is_some() {
        drop_attestation(tx, node_id)?;
    }
    Ok(())
}

/// Retires evidence, settled or in flight, of a lane with deps that names another baseline than the enforced one.
pub(crate) fn drop_foreign_baseline(tx: &mut Tx, node_id: &str) -> Result<(), Rejection> {
    let state = tx.state();
    if state.internal.pipelining.deps_of(node_id).next().is_none() {
        return Ok(());
    }
    let Some(measured) = attestation(state, node_id).map(|a| a.baseline_id.clone()) else {
        return Ok(());
    };
    let Some(enforced) = verify::enforced_baseline(tx, node_id)?.filter(|b| *b != measured) else {
        return Ok(());
    };
    tracing::info!(node = %node_id, %measured, %enforced, "the enforced baseline changed; retiring the lane's evidence");
    drop_attestation(tx, node_id)
}

/// Call after the contract row is stored: every unfinished lane working from a lower version needs a run.
pub(crate) fn on_contract_published(
    tx: &mut Tx,
    mission_id: &str,
    name: &str,
) -> Result<(), Rejection> {
    let internal = tx.internal_ref();
    if internal.pipelining.upstreams.is_empty() {
        return Ok(());
    }
    let published = tx
        .get::<v1::Contract>(&contracts::contract_id(mission_id, name))
        .map_or(0, |contract| contract.version);
    let behind: Vec<String> = internal
        .pipelining
        .upstreams
        .keys()
        .filter(|id| {
            internal
                .nodes
                .get(*id)
                .is_some_and(|meta| meta.mission_id == mission_id && !meta.done)
                && internal.pipelining.deps_of(id).any(|(_, dep)| {
                    dep.consumed_contracts
                        .get(name)
                        .is_some_and(|consumed| *consumed < published)
                })
        })
        .cloned()
        .collect();
    for id in behind {
        enqueue(tx, &id, None);
    }
    Ok(())
}

/// `(evidence_revision, ownership_version)`.
pub(crate) fn scope_stamp(state: &DaemonState, node_id: &str) -> (u64, u64) {
    state.get::<v1::PlanNode>(node_id).map_or((0, 0), |node| {
        (node.evidence_revision, node.ownership_version)
    })
}

/// The daemon's own lock handoff only widens scope, so an attestation current at `before` stays current.
pub(crate) fn carry_attestation(tx: &mut Tx, node_id: &str, before: (u64, u64)) {
    if tx
        .internal_ref()
        .pipelining
        .deps_of(node_id)
        .next()
        .is_none()
    {
        return;
    }
    let Some(mut carried) = attestation(tx.state(), node_id)
        .filter(|a| {
            a.passed == Some(true) && (a.evidence_revision, a.scope_grant_version) == before
        })
        .cloned()
    else {
        return;
    };
    (carried.evidence_revision, carried.scope_grant_version) = scope_stamp(tx.state(), node_id);
    tx.internal()
        .nodes
        .modify(node_id, |meta| meta.attestation = Some(carried));
}

/// Retires the attestation and every verify attempt behind it; a claimed attempt can no longer settle.
#[doc(hidden)]
pub fn drop_attestation(tx: &mut Tx, node_id: &str) -> Result<(), Rejection> {
    let mut node = live_node(tx, node_id)?;
    tx.internal()
        .nodes
        .modify(node_id, |meta| meta.attestation = None);
    verify::retire_pending_attempts(tx, node_id)?;
    // evidence_revision is versioned apart from revision, as in `plan_verify_lane`.
    node.evidence_revision += 1;
    tx.put(node);
    Ok(())
}

/// Drops evidence at any commit other than `tip`; `moved` also retires evidence and reviewers still in flight.
#[doc(hidden)]
pub fn drop_stale_evidence(
    tx: &mut Tx,
    node_id: &str,
    tip: &str,
    moved: bool,
) -> Result<(), Rejection> {
    if moved || attestation(tx.state(), node_id).is_some_and(|a| a.head_sha != tip) {
        drop_attestation(tx, node_id)?;
    }
    let reviewed_elsewhere = live_node(tx, node_id)?
        .reviewed_sha
        .is_some_and(|reviewed| reviewed != tip);
    if moved || reviewed_elsewhere {
        review_gates::invalidate_review(tx, node_id)?;
        // The daemon caused this re-review, so it must not run the lane into the review-round cap.
        tx.internal().nodes.modify(node_id, |meta| {
            meta.review_rounds_seeded = true;
            meta.review_rounds = meta.review_rounds.min(1);
        });
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
