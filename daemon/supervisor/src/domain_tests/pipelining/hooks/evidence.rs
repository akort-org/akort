//! What a handoff keeps and what a reconcile drops.

use rusqlite::params;

use super::*;
use crate::plan_engine::verify;
use crate::state::ReviewBinding;

/// Widens N's scope as the lock handoff does, then carries; returns whether the attestation is current.
fn hand_off(tx: &mut Tx) -> Result<bool, Rejection> {
    let before = scope_stamp(tx.state(), N);
    let mut node = live_node(tx, N)?;
    node.evidence_revision += 1;
    node.ownership_version += 1;
    tx.put(node);
    carry_attestation(tx, N, before);
    let now = scope_stamp(tx.state(), N);
    Ok(attestation(tx.state(), N)
        .is_some_and(|a| (a.evidence_revision, a.scope_grant_version) == now))
}

#[tokio::test]
async fn a_handoff_carries_only_a_current_passing_attestation_of_a_lane_with_deps() {
    let f = Fixture::new().await;
    let carried = f
        .run(|tx| {
            attest(tx, '2', Some(true));
            let current = hand_off(tx)?;
            attest(tx, '2', Some(false));
            let failing = hand_off(tx)?;
            attest(tx, '2', Some(true));
            let mut node = live_node(tx, N)?;
            node.evidence_revision += 1;
            tx.put(node);
            let stale = hand_off(tx)?;
            attest(tx, '2', Some(true));
            remove_nodes(tx, &[P.to_owned()].into())?;
            Ok([current, failing, stale, hand_off(tx)?])
        })
        .await;
    assert_eq!(carried, [true, false, false, false]);
}

/// Mints an attempt through the production command and returns its id.
fn verify_at(tx: &mut Tx, head: char) -> Result<String, Rejection> {
    let target = v1::Target {
        node_id: Some(N.to_owned()),
        ..Default::default()
    };
    let request = v1::PlanVerifyLaneRequest {
        meta: Some(v1::CommandMeta {
            target: Some(target),
            ..Default::default()
        }),
        baseline_ref: None,
        head_sha: sha(head),
    };
    verify::plan_verify_lane(tx, &request)?;
    Ok(attestation(tx.state(), N)
        .expect("minted")
        .attempt_id
        .clone())
}

#[tokio::test]
async fn dropping_an_attestation_retires_pending_and_claimed_attempts() {
    for claimed in [false, true] {
        let f = Fixture::new().await;
        let attempt = f.run(|tx| verify_at(tx, '2')).await;
        let before = f.node(N);
        let key = verify::intent_key(&attempt);
        let row = key.clone();
        f.run(move |tx| {
            if claimed {
                let sql = "UPDATE outbox SET state = 'claimed' WHERE intent_key = ?1";
                assert_eq!(tx.sql.execute(sql, params![row]).expect("claim"), 1);
            }
            drop_attestation(tx, N)
        })
        .await;
        assert_eq!(f.attestation(), None);
        assert_eq!(f.node(N).evidence_revision, before.evidence_revision + 1);
        assert_eq!(f.node(N).revision, before.revision);
        let state: String = f
            .daemon
            .query_ledger(move |sql| {
                let query = "SELECT state FROM outbox WHERE intent_key = ?1";
                Ok(sql.query_row(query, params![key], |row| row.get(0))?)
            })
            .await
            .expect("row");
        assert_eq!(state, if claimed { "claimed" } else { "done" });
        let settled = f
            .try_run(move |tx| verify::settle_attempt(tx, N, &attempt, true))
            .await;
        assert_eq!(
            settled.expect_err("retired").code(),
            Some(IssueCode::StaleTurn)
        );
    }
}

fn rounds(f: &Fixture) -> (bool, u32) {
    f.daemon.read(|s| {
        let meta = &s.internal.nodes[N];
        (meta.review_rounds_seeded, meta.review_rounds)
    })
}

#[tokio::test]
async fn evidence_at_the_tip_survives_and_evidence_elsewhere_goes() {
    let f = Fixture::new().await;
    f.run(|tx| {
        attest(tx, '2', Some(true));
        let mut node = live_node(tx, N)?;
        node.reviewed_sha = Some(sha('2'));
        node.verdict = Some(v1::Verdict::Approve as i32);
        node.review_count = 3;
        tx.put(node);
        tx.internal().nodes.modify(N, |meta| meta.review_rounds = 3);
        Ok(())
    })
    .await;
    let before = f.node(N);
    f.run(|tx| drop_stale_evidence(tx, N, &sha('2'), false))
        .await;
    assert_eq!(f.node(N), before);
    assert!(f.attestation().is_some());
    assert_eq!(rounds(&f), (false, 3));

    f.run(|tx| drop_stale_evidence(tx, N, &sha('3'), false))
        .await;
    assert_eq!(f.attestation(), None);
    assert_eq!((f.node(N).verdict, f.node(N).reviewed_sha), (None, None));
    assert_eq!(
        rounds(&f),
        (true, 1),
        "one free round is left and the history never reseeds it"
    );
}

#[tokio::test]
async fn a_move_retires_a_first_reviewer_with_no_verdict_yet() {
    let f = Fixture::new().await;
    let node = f.node(N);
    let binding = ReviewBinding {
        lane_id: N.to_owned(),
        head_sha: sha('2'),
        round: 1,
        structural_revision: node.structural_revision,
        review_generation: node.review_generation,
        ..Default::default()
    };
    let submit = v1::ReviewSubmitRequest {
        review_round: 1,
        reviewed_sha: sha('2'),
        ..Default::default()
    };
    assert!(review_gates::binding_matches(&binding, &submit, &f.node(N)).is_ok());
    f.run(|tx| drop_stale_evidence(tx, N, &sha('3'), true))
        .await;
    assert!(matches!(
        review_gates::binding_matches(&binding, &submit, &f.node(N)),
        Err(review_gates::BindingMismatch::Stale(_))
    ));
}
