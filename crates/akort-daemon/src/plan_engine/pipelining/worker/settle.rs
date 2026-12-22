//! The settle transaction: writes a plan's result and retires the evidence it outdates.

use std::collections::BTreeMap;

use super::super::git::needs;
use super::super::reconcile::{self, Facts};
use super::super::{
    BaselineChange, BumpObservation, ContractBump, NeedsReconcile, Plan, ReconcileReason,
    ReconcileState, Upstream, gate, hooks, store,
};
use super::claim;
use crate::error::Rejection;
use crate::plan_engine::{live_node, put_node};
use crate::storage::Tx;

const SHOWN: usize = 3;

pub(super) struct Settlement {
    /// Where the lane is now; `None` when that is unknown.
    pub tip: Option<String>,
    pub moved: bool,
    pub plan: Plan,
    /// By prerequisite id, for bumps this run saw first.
    pub observations: BTreeMap<String, BumpObservation>,
}

impl Settlement {
    /// The lane moved to `tip`; nothing else is known about it.
    pub(super) fn evidence_only(tip: String) -> Self {
        Self {
            tip: Some(tip),
            moved: true,
            plan: Plan {
                updates: Vec::new(),
                baseline: None,
            },
            observations: BTreeMap::new(),
        }
    }

    /// Records `record` on every dep.
    pub(super) fn refusal(facts: &Facts, record: &NeedsReconcile) -> Self {
        Self {
            tip: None,
            moved: false,
            plan: reconcile::refuse(facts, record).plan,
            observations: BTreeMap::new(),
        }
    }
}

fn bump_record(live: &[ContractBump], tip: Option<&str>) -> NeedsReconcile {
    let shown: Vec<String> = live
        .iter()
        .take(SHOWN)
        .map(|bump| format!("{} v{}->v{}", bump.name, bump.consumed, bump.published))
        .collect();
    let detail = format!(
        "contract {}{} published during the reconcile: adapt the lane and commit on top of {} (git commit --allow-empty if it is compatible), then rerun reconcile_upstream",
        shown.join(", "),
        if live.len() > SHOWN { " and more" } else { "" },
        tip.unwrap_or("its tip"),
    );
    NeedsReconcile {
        bumped_contracts: live.to_vec(),
        ..needs(ReconcileReason::ContractBumped, &detail, Vec::new())
    }
}

/// Makes `state` report exactly the bumps that are live in this transaction.
fn surface_bumps(state: &mut ReconcileState, live: &[ContractBump], tip: Option<&str>) {
    let reported =
        matches!(state, ReconcileState::NeedsReconcile(record) if record.bumped_contracts == live);
    if !live.is_empty() && !reported {
        *state = ReconcileState::NeedsReconcile(bump_record(live, tip));
    }
}

const fn is_reconciled(state: &ReconcileState) -> bool {
    matches!(state, ReconcileState::Reconciled { .. })
}

/// Evidence, settled or in flight, survives a new baseline only if it was measured against exactly that one; without a computed one none does.
fn retire_other_baselines(tx: &mut Tx, node_id: &str, unchecked: bool) -> Result<(), Rejection> {
    let internal = tx.internal_ref();
    let measured = internal
        .nodes
        .get(node_id)
        .and_then(|meta| meta.attestation.as_ref())
        .map(|attestation| attestation.baseline_id.clone());
    let Some(measured) = measured else {
        return Ok(());
    };
    let in_force = internal.pipelining.baselines.get(node_id);
    if !unchecked && in_force.is_some_and(|baseline| baseline.sha == measured) {
        return Ok(());
    }
    tracing::info!(%node_id, %measured, in_force = ?in_force.map(|baseline| &baseline.sha), "the lane's baseline changed; retiring its evidence");
    hooks::drop_attestation(tx, node_id)
}

/// Writes `settlement` for the node of `facts`, which this transaction has just read or compared.
pub(super) fn apply(
    tx: &mut Tx,
    facts: &Facts,
    mut settlement: Settlement,
) -> Result<(), Rejection> {
    let node_id = facts.node_id.as_str();
    let revision = live_node(tx, node_id)?.revision;
    let tip = settlement.tip.as_deref();
    let mut renewed = settlement.moved;
    let mut rebased = settlement.plan.baseline.is_some();
    for update in settlement.plan.updates {
        let id = update.prerequisite_id.as_str();
        let stored = tx.internal_ref().pipelining.upstream(node_id, id);
        let Some(Upstream::Speculative(before)) = stored.cloned() else {
            tracing::warn!(%node_id, prerequisite_id = id, "planned upstream is no longer recorded; its result is dropped");
            continue;
        };
        let mut dep = before.clone();
        dep.proof = update.proof;
        dep.state = update.state;
        if let Some(answered) = update.acknowledged {
            let live = gate::live_bumps(tx.state(), node_id, &before);
            if live == answered.bumps && before.bump.as_ref() == Some(&answered) {
                let taken = answered.bumps.into_iter();
                dep.consumed_contracts
                    .extend(taken.map(|bump| (bump.name, bump.published)));
                dep.bump = None;
                renewed = true;
            } else {
                tracing::warn!(%node_id, prerequisite_id = id, ?answered, ?live, "an acknowledgement was overtaken before it was stored; it is dropped");
            }
        }
        let live = gate::live_bumps(tx.state(), node_id, &dep);
        surface_bumps(&mut dep.state, &live, tip);
        let bumped = matches!(&dep.state, ReconcileState::NeedsReconcile(record) if record.reason == ReconcileReason::ContractBumped);
        if bumped && !live.is_empty() {
            let planned = settlement.observations.remove(id);
            let known = planned.or(dep.bump.take());
            dep.bump = known.filter(|seen| seen.bumps == live).or_else(|| {
                tip.map(|tip| BumpObservation {
                    bumps: live,
                    observed_tip: tip.to_owned(),
                })
            });
        }
        renewed |= dep.state.settled() && !before.state.settled();
        rebased |= is_reconciled(&dep.state) && !is_reconciled(&before.state);
        if dep != before {
            store::put_upstream(tx, node_id, id, Upstream::Speculative(dep))?;
        }
    }
    if let (true, Some(tip)) = (renewed, tip) {
        hooks::drop_stale_evidence(tx, node_id, tip, settlement.moved)?;
    }
    let known = |tx: &Tx| {
        let stored = tx.internal_ref().pipelining.baselines.get(node_id);
        stored.map_or_else(Vec::new, |baseline| baseline.conflicts.clone())
    };
    let checked = known(tx);
    match settlement.plan.baseline {
        Some(BaselineChange::Set(baseline)) => store::put_baseline(tx, node_id, baseline)?,
        Some(BaselineChange::Drop) => store::drop_baseline(tx, node_id)?,
        None => {}
    }
    if rebased {
        let unchecked = known(tx).iter().any(|path| !checked.contains(path));
        retire_other_baselines(tx, node_id, unchecked)?;
    }
    let node = live_node(tx, node_id)?;
    if node.revision == revision {
        put_node(tx, node);
    }
    Ok(())
}

/// Records on every dep that the reconciler stopped retrying; only a new trigger runs the lane again.
pub(super) fn give_up(tx: &mut Tx, node_id: &str, why: &str) -> Result<(), Rejection> {
    if claim::retired(tx.state(), node_id).is_some() {
        return Ok(());
    }
    let facts = claim::gather(tx, node_id, None)?.facts;
    let detail = format!(
        "gave up after {} runs: {why}; let the lane settle, then rerun reconcile_upstream",
        claim::MAX_CLAIMS
    );
    let record = needs(ReconcileReason::GitFailed, &detail, Vec::new());
    apply(tx, &facts, Settlement::refusal(&facts, &record))
}
