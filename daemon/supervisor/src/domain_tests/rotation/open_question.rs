//! A rotation restarts its agent, so it waits while the agent waits for an answer.

use super::*;
use crate::state::{ActiveAttempt, AttemptKey, AttemptKind, AttemptPhase};
use crate::usage::UsageSample;

const QUESTION: &str = "request-rot";

/// Ends the lead's turn the way a settle does; an `Err` here would roll the settle back.
async fn settle(daemon: &AkortDaemon, tokens: u64) {
    daemon
        .host(move |tx| {
            let meta = tx.internal().agents.get_mut(LEAD).unwrap();
            meta.turn_settled = true;
            let settled = ActiveAttempt {
                intent_key: "send:rot".into(),
                turn_id: meta.turn_id.clone(),
                turn_generation: meta.turn_generation,
                kind: AttemptKind::Send,
                key: AttemptKey {
                    harness_key: "claude".into(),
                    provider_key: "anthropic".into(),
                    account_key: ACCOUNT_A.into(),
                },
                session_gen: LIVE_SESSION as i64,
                session_bind_token: String::new(),
                pin_generation: 3,
                phase: AttemptPhase::Reserved,
            };
            let sample = UsageSample {
                context_tokens: tokens,
                session: Some(session_on(ACCOUNT_A, LIVE_SESSION)),
                ..Default::default()
            };
            arm_on_settle_in_tx(tx, LEAD, &settled, Some(&sample)).map(drop)
        })
        .await
        .unwrap()
        .expect("the settle commits");
}

async fn set_question(daemon: &AkortDaemon, open: bool) {
    daemon
        .host(move |tx| {
            tx.put(v1::OwnerRequest {
                r#ref: Some(tx.make_ref("requests", QUESTION, 1)),
                source_id: LEAD.into(),
                blocking: true,
                resolution: (!open).then(v1::RequestResolution::default),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
}

fn rotation_state(daemon: &AkortDaemon) -> RotationState {
    meta(daemon).rotation.expect("armed").state
}

#[tokio::test]
async fn a_rotation_waits_for_the_answer_and_maintenance_applies_it() {
    let (_dir, daemon) = setup("ship").await;
    set_question(&daemon, true).await;
    settle(&daemon, 195_000).await;
    assert_eq!(rotation_state(&daemon), RotationState::Pending);
    crate::rotation_sink::recover_pending(&daemon)
        .await
        .unwrap();
    assert_eq!(rotation_state(&daemon), RotationState::Pending);

    set_question(&daemon, false).await;
    crate::rotation_sink::recover_pending(&daemon)
        .await
        .unwrap();
    assert_eq!(rotation_state(&daemon), RotationState::Applied);
    daemon.shutdown();
}

#[tokio::test]
async fn a_rotation_kept_by_a_question_applies_when_the_next_turn_settles() {
    let (_dir, daemon) = setup("ship").await;
    set_question(&daemon, true).await;
    settle(&daemon, 195_000).await;
    set_question(&daemon, false).await;
    edit_meta(&daemon, |meta| {
        meta.turn_generation += 1;
        meta.turn_id = "turn-answered".into();
    })
    .await;
    settle(&daemon, 196_000).await;
    let rotation = meta(&daemon).rotation.expect("armed");
    assert_eq!(rotation.state, RotationState::Applied);
    assert_eq!(
        rotation.rotation_gen, 1,
        "the same rotation, not a second one"
    );
    daemon.shutdown();
}
