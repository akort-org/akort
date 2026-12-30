//! What `adopt_agent` does to a lane that already has evidence or settled upstreams.

use super::*;
use crate::plan_engine::pipelining::{NeedsReconcile, Proof, ReconcileBaseline, ReconcileReason};
use crate::plan_engine::test_support::enforced_baseline;

fn adopt(tx: &mut Tx, at: char) -> Result<(), Rejection> {
    let agent_id = seeded::AGENT_QUALITY;
    let evidence = AdoptEvidence {
        head_sha: sha(at),
        dirty_paths: Vec::new(),
        workspace_id: akort_daemon_mission::harness::workspace::agent_workspace_id(
            tx.state(),
            agent_id,
        ),
        workspace_path: None,
        git_dir: None,
        snapshot_fingerprint: None,
        tree_fingerprint: None,
        observed_node_revision: None,
        observed_agent_stamp: None,
        fence_required: false,
    };
    let request = AdoptRequest {
        agent_id,
        node_id: "n",
        mission_id: seeded::MISSION_LIVE,
    };
    plan_engine::adopt_agent(tx, &Actor::owner(), &request, &evidence).map(drop)
}

/// An attestation of `n` measured against `baseline`; `passed` is `None` while the attempt is open.
fn verified_against(tx: &mut Tx, baseline: char, passed: Option<bool>) {
    let node = tx.get::<v1::PlanNode>("n").cloned().expect("node");
    let attestation = Attestation {
        head_sha: sha('3'),
        baseline_id: sha(baseline),
        passed,
        evidence_revision: node.evidence_revision,
        ..Default::default()
    };
    tx.internal()
        .nodes
        .modify("n", |meta| meta.attestation = Some(attestation));
}

fn verified_baseline(tx: &Tx) -> Option<String> {
    let attestation = tx.internal_ref().nodes["n"].attestation.as_ref();
    attestation.map(|attestation| attestation.baseline_id.clone())
}

/// Counted after the adopting transaction committed; it cannot see its own intents.
async fn intents(fixture: &Fixture) -> i64 {
    let sql = "SELECT COUNT(*) FROM outbox WHERE kind = 'plan_reconcile' AND target_id = 'n'";
    let count = |tx: &mut Tx| Ok(tx.sql.query_row(sql, [], |row| row.get(0)).expect("count"));
    fixture.run(count).await.expect("intents")
}

#[tokio::test]
async fn adoption_records_the_obligation() {
    let fixture = Fixture::new();
    let body = |tx: &mut Tx| {
        pair(tx, UnlockOn::CodeReady, "")?;
        mark(tx, None)?;
        adopt(tx, '4')?;
        assert_eq!(row(tx), speculative(&[], None));
        Ok(())
    };
    fixture.run(body).await.expect("decide");
    assert_eq!(intents(&fixture).await, 0, "nothing to settle yet");
}

/// Adoption at `4…`; the enforced baseline is the stored one when there is one.
#[tokio::test]
async fn adoption_retires_evidence_against_another_baseline() {
    for (policy, stored, baseline, kept) in [
        (UnlockOn::CodeReady, None, '5', false),
        (UnlockOn::CodeReady, None, '4', true),
        (UnlockOn::CodeReady, Some('6'), '4', false),
        (UnlockOn::CodeReady, Some('6'), '6', true),
        (UnlockOn::Verified, None, '5', true),
    ] {
        for passed in [Some(true), Some(false), None] {
            let fixture = Fixture::new();
            let body = move |tx: &mut Tx| {
                pair(tx, policy, "")?;
                mark(tx, None)?;
                if let Some(stored) = stored {
                    let (sha, conflicts) = (sha(stored), Vec::new());
                    store::put_baseline(tx, "n", ReconcileBaseline { sha, conflicts })?;
                }
                verified_against(tx, baseline, passed);
                let before = tx.get::<v1::PlanNode>("n").expect("node").evidence_revision;
                adopt(tx, '4')?;
                let case = format!("{policy:?} {stored:?} {baseline} {passed:?}");
                assert_eq!(verified_baseline(tx), kept.then(|| sha(baseline)), "{case}");
                let after = tx.get::<v1::PlanNode>("n").expect("node").evidence_revision;
                assert_eq!(after, before + u64::from(!kept), "{case}");
                Ok(())
            };
            fixture.run(body).await.expect("decide");
        }
    }
}

#[tokio::test]
async fn adoption_settles_every_finished_upstream_into_the_new_baseline() {
    let blocked = ReconcileState::NeedsReconcile(NeedsReconcile {
        reason: ReconcileReason::NoSafeBase,
        detail: "no baseline".to_owned(),
        paths: Vec::new(),
        paths_total: 0,
        bumped_contracts: Vec::new(),
    });
    for (before, after) in [
        (ReconcileState::Clean, ReconcileState::None),
        (blocked.clone(), blocked),
    ] {
        let fixture = Fixture::new();
        let body = move |tx: &mut Tx| {
            pair(tx, UnlockOn::CodeReady, "")?;
            mark(tx, Some(sha('1')))?;
            finish(tx, "p");
            let Some(Upstream::Speculative(dep)) = speculative(&[], Some(sha('1'))) else {
                unreachable!()
            };
            let proof = Some(Proof {
                upstream_sha: sha('1'),
                tip: sha('3'),
            });
            let dep = SpeculativeDep { proof, ..dep };
            let state = before;
            let stored = SpeculativeDep {
                state,
                ..dep.clone()
            };
            store::put_upstream(tx, "n", "p", Upstream::Speculative(stored))?;
            adopt(tx, '4')?;
            let state = after;
            let expected = SpeculativeDep { state, ..dep };
            assert_eq!(row(tx), Some(Upstream::Speculative(expected)));
            Ok(())
        };
        fixture.run(body).await.expect("decide");
        assert_eq!(intents(&fixture).await, 1);
    }
}

#[tokio::test]
async fn an_obligation_recorded_after_adoption_retires_evidence_from_before_it() {
    let fixture = Fixture::new();
    let body = |tx: &mut Tx| {
        pair(tx, UnlockOn::CodeReady, "")?;
        verified_against(tx, '5', Some(true));
        adopt(tx, '4')?;
        assert_eq!(row(tx), None, "the upstream is not marked yet");
        assert_eq!(verified_baseline(tx), Some(sha('5')));
        mark(tx, None)?;
        record(tx, "n", LaunchKind::Late)?;
        assert_eq!(row(tx), speculative(&[], None));
        assert_eq!(verified_baseline(tx), None);
        Ok(())
    };
    fixture.run(body).await.expect("decide");
}

fn set_owner(tx: &mut Tx, owner: &str) -> Result<(), Rejection> {
    let mut meta = command_meta(v1::Target {
        node_id: Some("n".into()),
        ..Default::default()
    });
    let node = tx.get::<v1::PlanNode>("n").expect("node");
    meta.as_mut().expect("meta").expected_revision = node.revision;
    let request = v1::EditNodeRequest {
        meta,
        patch_ref: Some(v1::Ref {
            kind: "owner".into(),
            id: owner.into(),
            ..Default::default()
        }),
    };
    plan_engine::edit_node(tx, &request).map(drop)
}

/// Adopted at `4…` with `6…` stored; `obliged` lanes have a dep, or an edge whose upstream is not marked yet.
#[tokio::test]
async fn ending_an_adoption_leaves_no_enforced_baseline_and_no_evidence_from_it() {
    for (policy, marked, obliged) in [
        (UnlockOn::CodeReady, true, true),
        (UnlockOn::CodeReady, false, true),
        (UnlockOn::Verified, false, false),
    ] {
        for passed in [Some(true), None] {
            let fixture = Fixture::new();
            let body = move |tx: &mut Tx| {
                pair(tx, policy, "")?;
                if marked {
                    mark(tx, None)?;
                }
                let (stored, conflicts) = (sha('6'), Vec::new());
                let baseline = ReconcileBaseline {
                    sha: stored,
                    conflicts,
                };
                store::put_baseline(tx, "n", baseline)?;
                adopt(tx, '4')?;
                assert_eq!(enforced_baseline(tx, "n")?, Some(sha('6')));
                verified_against(tx, '6', passed);
                assert!(tx.internal_ref().nodes["n"].running, "edited while running");
                let before = tx.get::<v1::PlanNode>("n").cloned().expect("node");
                set_owner(tx, "someone")?;
                let kept = (!obliged).then(|| sha('6'));
                assert_eq!(
                    verified_baseline(tx),
                    kept,
                    "{policy:?} {marked} {passed:?}"
                );
                let after = tx.get::<v1::PlanNode>("n").cloned().expect("node");
                assert_eq!(after.revision, before.revision + 1);
                let bumped = before.evidence_revision + u64::from(obliged);
                assert_eq!(after.evidence_revision, bumped);
                assert_eq!(enforced_baseline(tx, "n")?, None);
                set_owner(tx, seeded::AGENT_QUALITY)?;
                assert_eq!(enforced_baseline(tx, "n")?, None, "changed back");
                Ok(())
            };
            fixture.run(body).await.expect("decide");
        }
    }
}

#[tokio::test]
async fn a_new_adoption_retires_evidence_from_after_the_last_one() {
    let fixture = Fixture::new();
    let body = |tx: &mut Tx| {
        pair(tx, UnlockOn::CodeReady, "")?;
        mark(tx, None)?;
        adopt(tx, '4')?;
        set_owner(tx, "")?;
        verified_against(tx, '4', Some(true));
        tx.internal().nodes.modify("n", |meta| meta.running = false);
        adopt(tx, '5')?;
        assert_eq!(verified_baseline(tx), None);
        Ok(())
    };
    fixture.run(body).await.expect("decide");
}
