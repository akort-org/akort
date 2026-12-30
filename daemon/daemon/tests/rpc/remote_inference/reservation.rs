//! A slot is reserved only from the intent committed with the agent's current pin, on the host that pin infers on.

use super::admission::Rig;
use super::*;

const LEASES: &str = "SELECT COUNT(*) FROM inference_slot_leases";
const OPEN_INTENTS: &str =
    "SELECT COUNT(*) FROM outbox WHERE kind = 'inference_slot_reserve' AND state != 'done'";

fn pin(rig: &Rig) -> v1::Pin {
    let stored = rig.local.read(|s| s.get::<v1::Pin>(&rig.agent).cloned());
    stored.expect("pin")
}

fn assert_code(refused: &tonic::Status, code: &str) {
    assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
    assert_eq!(refused.message(), code);
}

/// Falls back while the peer commits the slot and every acknowledgment is lost; returns the remote pin.
async fn unacknowledged(rig: &Rig) -> v1::Pin {
    rig.peer.drop_next_acks(3);
    let held = rig.fall_back().await.expect_err("no acknowledgment");
    assert_eq!(held.code(), tonic::Code::Unavailable);
    let remote = pin(rig);
    assert_eq!(
        (remote.generation, &remote.inference_slot_lease_id),
        (2, &None)
    );
    assert_eq!(count(&rig.studio, LEASES), 1, "the peer granted it");
    assert_eq!(count(&rig.local, OPEN_INTENTS), 1);
    remote
}

#[tokio::test]
async fn a_local_pin_never_takes_a_slot_of_a_linked_peer() {
    let rig = Rig::new("slot-local-pin").await;
    let before = pin(&rig);
    let fallback = rig
        .local
        .fallback_to_remote_inference(&rig.agent, 0, None, &rig.peer)
        .await
        .expect_err("ordinal 0 is the local primary");
    assert_code(&fallback, "ISSUE_CODE_INVALID_ARGUMENT");
    let direct = rig
        .local
        .reserve_pending_inference(&rig.agent, &rig.peer)
        .await
        .expect_err("a local pin infers here");
    assert_code(&direct, "ISSUE_CODE_INVALID_ARGUMENT");
    assert_eq!(pin(&rig), before);
    assert_eq!(count(&rig.studio, LEASES), 0);
}

#[tokio::test]
async fn another_peer_never_answers_the_reservation_of_a_pin() {
    let rig = Rig::new("slot-other-peer").await;
    let lab_dir = TestDir::new("slot-other-peer-lab");
    let lab = linked_peer(&lab_dir, ids::ENV_LAB, clock()).await;
    let other = LoopbackPeer::new(lab.clone());
    let before = pin(&rig);
    let first = rig
        .local
        .fallback_to_remote_inference(&rig.agent, 3, None, &other)
        .await
        .expect_err("the entry infers on the studio");
    assert_code(&first, "ISSUE_CODE_INVALID_ARGUMENT");
    assert_eq!(pin(&rig), before);

    let remote = unacknowledged(&rig).await;
    let retried = rig
        .local
        .fallback_to_remote_inference(&rig.agent, 3, None, &other)
        .await
        .expect_err("a retry goes to the same host");
    assert_code(&retried, "ISSUE_CODE_INVALID_ARGUMENT");
    let direct = rig
        .local
        .reserve_pending_inference(&rig.agent, &other)
        .await
        .expect_err("a retry goes to the same host");
    assert_code(&direct, "ISSUE_CODE_INVALID_ARGUMENT");
    assert_eq!(pin(&rig), remote);
    assert_eq!(count(&lab, LEASES), 0);
    assert_eq!(count(&rig.local, OPEN_INTENTS), 1, "still to be answered");
}

#[tokio::test]
async fn a_retry_after_the_pin_moved_reserves_nothing_for_the_new_pin() {
    let rig = Rig::new("slot-moved-pin").await;
    let local_route = pin(&rig).route;
    let remote = unacknowledged(&rig).await;
    // First another pin of the same remote route, then one that infers here.
    for (route, code) in [
        (remote.route.clone(), "ISSUE_CODE_GATE_BLOCKED"),
        (local_route, "ISSUE_CODE_INVALID_ARGUMENT"),
    ] {
        let mut moved = pin(&rig);
        moved.generation += 1;
        moved.route = route;
        let stored = moved.clone();
        rig.write(move |tx| tx.put(stored)).await;
        let retried = rig.fall_back().await.expect_err("the pin moved");
        assert_code(&retried, code);
        let direct = rig
            .local
            .reserve_pending_inference(&rig.agent, &rig.peer)
            .await
            .expect_err("the pin moved");
        assert_code(&direct, code);
        assert_eq!(pin(&rig), moved, "no lease is attached");
        assert_eq!(count(&rig.studio, LEASES), 1, "no second slot");
        assert_eq!(count(&rig.local, OPEN_INTENTS), 1, "the old one stays open");
    }

    let old = remote.generation;
    let released = rig
        .local
        .release_inference_reservation(&rig.agent, old, &rig.peer)
        .await;
    released.expect("the superseded slot is released");
    assert_eq!(count(&rig.local, OPEN_INTENTS), 0);
    let reserved = format!("{LEASES} WHERE state = 'reserved'");
    assert_eq!(count(&rig.studio, &reserved), 0);
}

#[tokio::test]
async fn a_retry_after_lost_acknowledgments_attaches_the_lease_already_granted() {
    let rig = Rig::new("slot-lost-ack").await;
    let remote = unacknowledged(&rig).await;
    // The intent names the turn it was committed in, whatever the agent runs by the time of the retry.
    let agent = rig.agent.clone();
    rig.write(move |tx| {
        let meta = tx.internal().agents.get_mut(&agent).expect("meta");
        meta.turn_id = "a-later-turn".into();
    })
    .await;
    let attached = rig.fall_back().await.expect("the retry resolves");
    let lease = attached.inference_slot_lease_id.clone().expect("lease");
    assert_eq!(attached.generation, remote.generation);
    let granted = format!("{LEASES} WHERE lease_id = '{lease}' AND state = 'reserved'");
    assert_eq!(count(&rig.studio, &granted), 1);
    assert_eq!(count(&rig.studio, LEASES), 1, "one slot in all");
    assert_eq!(count(&rig.local, OPEN_INTENTS), 0);

    let again = rig.fall_back().await.expect("nothing is left to do");
    assert_eq!(again, attached);
    assert_eq!(count(&rig.studio, LEASES), 1);
}
