//! A slot is reserved only from the intent committed with the agent's current pin, on the host that pin infers on.

use akort_daemon_kernel::state::InferenceReservation;
use akort_daemon_kernel::storage::Tx;
use akort_daemon_mission::remote::{
    PeerError, RemotePeer, SlotLease, SlotReservation, TransferReceipt,
};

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
    for (route, fallback_code, direct_code) in [
        (
            remote.route.clone(),
            "ISSUE_CODE_GATE_BLOCKED",
            "ISSUE_CODE_GATE_BLOCKED",
        ),
        (
            local_route,
            "ISSUE_CODE_REVISION_CONFLICT",
            "ISSUE_CODE_INVALID_ARGUMENT",
        ),
    ] {
        let mut moved = pin(&rig);
        moved.generation += 1;
        moved.route = route;
        let stored = moved.clone();
        rig.write(move |tx| tx.put(stored)).await;
        let retried = rig.fall_back().await.expect_err("the pin moved");
        assert_code(&retried, fallback_code);
        let direct = rig
            .local
            .reserve_pending_inference(&rig.agent, &rig.peer)
            .await
            .expect_err("the pin moved");
        assert_code(&direct, direct_code);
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

/// Replaces the agent's remote pin with the next one on the same route and commits its reservation, as a route switch does.
fn switch_pin(tx: &mut Tx, agent: &str) {
    let mut next = tx.get::<v1::Pin>(agent).cloned().expect("pin");
    assert_eq!(next.generation, 2, "the fallback committed its pin first");
    next.generation = 3;
    next.inference_slot_lease_id = None;
    let reservation = SlotReservation {
        origin_environment_id: tx.env.to_owned(),
        agent_id: agent.to_owned(),
        turn_id: tx.internal_ref().agents[agent].turn_id.clone(),
        pin_generation: next.generation,
    };
    let held = InferenceReservation {
        agent_id: agent.to_owned(),
        turn_id: reservation.turn_id.clone(),
        account_key: next.account_key.clone(),
        pin_generation: next.generation,
        lease_id: None,
    };
    let key = reservation.intent_key();
    let payload = serde_json::to_vec(&reservation).expect("payload");
    let reservations = &mut tx.internal().inference_reservations;
    reservations.insert(key.clone(), held);
    tx.enqueue(key, "inference_slot_reserve", ("agents", agent), payload);
    tx.put(next);
}

/// Counts what the studio is asked, and may switch the agent's pin while it answers the first reservation.
struct WatchedPeer<'a> {
    rig: &'a Rig,
    switches: bool,
    asked: AtomicUsize,
    released: AtomicUsize,
}

impl<'a> WatchedPeer<'a> {
    fn new(rig: &'a Rig, switches: bool) -> Self {
        Self {
            rig,
            switches,
            asked: AtomicUsize::new(0),
            released: AtomicUsize::new(0),
        }
    }

    fn counts(&self) -> (usize, usize) {
        let read = |count: &AtomicUsize| count.load(Ordering::SeqCst);
        (read(&self.asked), read(&self.released))
    }
}

impl RemotePeer for WatchedPeer<'_> {
    fn environment_id(&self) -> &str {
        self.rig.peer.environment_id()
    }

    fn reserve_inference_slot(
        &self,
        reservation: SlotReservation,
    ) -> Io<'_, Result<SlotLease, PeerError>> {
        Box::pin(async move {
            let is_first = self.asked.fetch_add(1, Ordering::SeqCst) == 0;
            let lease = self.rig.peer.reserve_inference_slot(reservation).await;
            if self.switches && is_first {
                let agent = self.rig.agent.clone();
                self.rig.write(move |tx| switch_pin(tx, &agent)).await;
            }
            lease
        })
    }

    fn release_inference_slot(
        &self,
        origin_environment_id: String,
        lease_id: String,
    ) -> Io<'_, Result<(), PeerError>> {
        self.released.fetch_add(1, Ordering::SeqCst);
        let peer = &self.rig.peer;
        peer.release_inference_slot(origin_environment_id, lease_id)
    }

    fn accept_transfer(&self, handoff: v1::Handoff) -> Io<'_, Result<TransferReceipt, PeerError>> {
        self.rig.peer.accept_transfer(handoff)
    }
}

/// The pin that replaced the fallback's own, without a lease until a retry reserves for it.
async fn assert_replacement_reserves_by_itself(rig: &Rig) {
    let replaced = pin(rig);
    assert_eq!(
        (replaced.generation, &replaced.inference_slot_lease_id),
        (3, &None)
    );
    let retried = rig.local.reserve_pending_inference(&rig.agent, &rig.peer);
    let retried = retried.await.expect("the replacement's own reservation");
    assert_eq!(retried.generation, 3);
    assert!(retried.inference_slot_lease_id.is_some());
}

#[tokio::test]
async fn a_switch_between_the_pin_and_its_reservation_asks_the_peer_nothing() {
    let rig = Rig::new("slot-switch-between").await;
    let peer = WatchedPeer::new(&rig, false);
    let agent = rig.agent.clone();
    // The writer takes jobs in order: the fallback's pin, then this switch, then the fallback's second step.
    let (refused, ()) = tokio::join!(
        biased;
        rig.local.fallback_to_remote_inference(&rig.agent, 3, None, &peer),
        rig.write(move |tx| switch_pin(tx, &agent)),
    );
    let refused = refused.expect_err("another pin is current");
    assert_code(&refused, "ISSUE_CODE_REVISION_CONFLICT");
    assert_eq!(peer.counts(), (0, 0));
    assert_eq!(count(&rig.studio, LEASES), 0);
    assert_replacement_reserves_by_itself(&rig).await;
    assert_eq!(count(&rig.studio, LEASES), 1);
}

#[tokio::test]
async fn a_switch_while_the_peer_answers_releases_the_slot_and_leaves_the_new_pin_alone() {
    let rig = Rig::new("slot-switch-during").await;
    let peer = WatchedPeer::new(&rig, true);
    let refused = rig
        .local
        .fallback_to_remote_inference(&rig.agent, 3, None, &peer)
        .await
        .expect_err("another pin is current");
    assert_code(&refused, "ISSUE_CODE_REVISION_CONFLICT");
    assert_eq!(peer.counts(), (1, 1));
    let states = |state: &str| {
        let leases = format!("{LEASES} WHERE state = '{state}'");
        count(&rig.studio, &leases)
    };
    assert_eq!((states("reserved"), states("released")), (0, 1));
    assert_eq!(count(&rig.local, OPEN_INTENTS), 1, "only the new pin's");
    assert_replacement_reserves_by_itself(&rig).await;
    assert_eq!((states("reserved"), states("released")), (1, 1));
}

#[tokio::test]
async fn a_retry_never_takes_a_pin_whose_policy_entry_was_edited_for_its_own() {
    let rig = Rig::new("slot-edited-entry").await;
    let remote = unacknowledged(&rig).await;
    let committed = remote.route.clone().expect("route");
    let name_model = async |model: String| {
        rig.write(move |tx| {
            let entries = tx.rows::<v1::FallbackEntry>().values();
            let mut remote = entries.filter(|entry| entry.ordinal == 3);
            let mut entry = remote.next().cloned().expect("the studio entry");
            entry.route.as_mut().expect("route").model_key = model;
            tx.put(entry);
        })
        .await;
    };
    name_model("another-model".into()).await;
    let peer = WatchedPeer::new(&rig, false);
    let refused = rig
        .local
        .fallback_to_remote_inference(&rig.agent, 3, None, &peer)
        .await
        .expect_err("the pin runs another route");
    assert_code(&refused, "ISSUE_CODE_REVISION_CONFLICT");
    assert_eq!(peer.counts(), (0, 0));
    assert_eq!(pin(&rig), remote);
    assert_eq!(count(&rig.local, OPEN_INTENTS), 1);

    name_model(committed.model_key).await;
    let attached = rig.fall_back().await.expect("the entry names it again");
    assert_eq!(attached.generation, remote.generation);
    assert!(attached.inference_slot_lease_id.is_some());
    assert_eq!(count(&rig.studio, LEASES), 1);
}
