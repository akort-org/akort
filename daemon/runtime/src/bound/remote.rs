use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use akort_daemon_mission::mission::{bump, revision};
#[cfg(any(test, feature = "test-support"))]
use akort_daemon_mission::remote::enqueue_slot_reservation;
use akort_daemon_mission::remote::{
    PEER_ATTEMPTS, PeerError, RemotePeer, SlotLease, SlotReservation, ToolCall, ToolExecutor,
    ToolOutcome, TransferReceipt, accept_transfer, close_reservation, mark_intent_done,
    reserve_slot, transfer_receipt_matches,
};
use akort_proto::v1;
#[cfg(any(test, feature = "test-support"))]
use akort_proto::v1::RouteEventKind;
use akort_proto::v1::{IssueCode, RouteExecutionMode};
use rusqlite::{OptionalExtension, params};
use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::error::{
    Rejection, invalid, issue, issue_status as map_issue, not_found, revision_conflict,
};
use crate::mesh::peer_envelope::{peer_message_key, peer_message_settled, verify_peer_envelope};
#[cfg(any(test, feature = "test-support"))]
use crate::routing::governance;
use crate::state::TransferAck;
use crate::storage::{Accepted, Decision, Tx};
use crate::{Io, scheduler};

/// What is left to do for the slot of an agent's current pin.
enum PinSlot {
    /// The pin already holds its lease.
    Held(Box<v1::Pin>),
    /// The committed reservation the peer still has to answer.
    Reserve(SlotReservation),
}

/// Reads the slot work of `agent_id`'s pin `generation`, a conflict once another pin is current. A reservation comes only
/// from the open intent committed with exactly this pin, and only for the host its route infers on; without one nothing
/// may be asked of `peer_env`.
fn pin_slot(
    tx: &Tx,
    agent_id: &str,
    generation: u64,
    peer_env: &str,
) -> Result<PinSlot, Rejection> {
    let pin = tx.get::<v1::Pin>(agent_id).ok_or_else(not_found)?;
    if pin.generation != generation {
        return Err(revision_conflict(pin.generation));
    }
    let route = pin.route.as_ref().ok_or_else(invalid)?;
    let mode = scheduler::validate_route(route, tx.env)?;
    if mode != RouteExecutionMode::RemoteInferenceLocalExecution || route.environment_id != peer_env
    {
        tracing::warn!(
            code = "inference_slot_wrong_host",
            agent_id,
            peer_env,
            pin_generation = pin.generation,
            "no inference slot was asked for: the agent's pin does not infer on this host"
        );
        return Err(invalid());
    }
    if pin.inference_slot_lease_id.is_some() {
        return Ok(PinSlot::Held(Box::new(pin.clone())));
    }
    let uncommitted = || {
        tracing::warn!(
            code = "inference_slot_without_intent",
            agent_id,
            pin_generation = pin.generation,
            "no inference slot was asked for: this pin has no open reservation"
        );
        issue(IssueCode::GateBlocked)
    };
    let reservations = &tx.internal_ref().inference_reservations;
    let (key, _) = reservations
        .iter()
        .find(|(_, held)| held.agent_id == agent_id && held.pin_generation == pin.generation)
        .ok_or_else(uncommitted)?;
    let unreadable = |error: &dyn std::fmt::Display| {
        tracing::error!(agent_id, intent_key = %key, %error, "a slot reservation intent cannot be read");
        issue(IssueCode::Unsupported)
    };
    let payload: Vec<u8> = tx
        .sql
        .query_row(
            "SELECT payload FROM outbox
             WHERE intent_key = ?1 AND kind = 'inference_slot_reserve' AND state != 'done'",
            params![key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| unreadable(&error))?
        .ok_or_else(uncommitted)?;
    let reservation: SlotReservation =
        serde_json::from_slice(&payload).map_err(|error| unreadable(&error))?;
    let is_of_pin = reservation.intent_key() == *key
        && reservation.origin_environment_id == tx.env
        && reservation.agent_id == agent_id
        && reservation.pin_generation == pin.generation;
    if !is_of_pin {
        return Err(unreadable(&"it names another pin"));
    }
    Ok(PinSlot::Reserve(reservation))
}

/// Verified peer delivery into the inbox, pending until applied and `complete_peer_message` runs.
pub fn deliver_peer_message(tx: &mut Tx, request: &v1::DeliverPeerMessageRequest) -> Decision {
    if request.origin_id.is_empty()
        || request.message_id.is_empty()
        || request.payload_ref.is_none()
    {
        return Err(invalid());
    }
    if tx.actor != tx.device {
        return Err(issue(IssueCode::PermissionDenied));
    }
    verify_peer_envelope(tx, tx.device, request)?;
    let digest = request
        .envelope
        .as_ref()
        .map(|envelope| akort_mesh::canon::sha256(&envelope.payload).to_vec())
        .ok_or_else(invalid)?;
    // An undecodable payload can never be applied, so it must not leave an Accepted inbox row.
    let payload = request
        .envelope
        .as_ref()
        .and_then(|envelope| {
            <v1::PeerPayload as prost::Message>::decode(envelope.payload.as_slice()).ok()
        })
        .ok_or_else(invalid)?;
    let id = peer_message_key(&request.origin_id, &request.message_id);
    if let Some(existing) = tx.get::<v1::HostReceipt>(&id) {
        if existing.payload_sha256 != digest {
            return Err(issue(IssueCode::IdempotencyConflict));
        }
        return Ok(match peer_message_settled(existing) {
            true => Accepted::completed(1, existing.r#ref.clone()),
            false => Accepted::intent(1, existing.r#ref.clone()),
        });
    }
    let receipt = v1::HostReceipt {
        r#ref: Some(tx.make_ref("host_receipts", &id, 1)),
        origin_environment_id: request.origin_id.clone(),
        message_id: request.message_id.clone(),
        payload_sha256: digest,
        receipt: Some(v1::Receipt {
            client_request_id: request.message_id.clone(),
            phase: Some(v1::ReceiptPhase::Accepted as i32),
            revision: 1,
            result: request.payload_ref.clone(),
            ..Default::default()
        }),
    };
    let result = receipt.r#ref.clone();
    tx.put(receipt);
    // Dispatch effects commit with the first inbox insert only (a replay returns above); a failed apply
    // rolls the receipt back with it. `owner_changed` is a no-op here and is applied by the peer router.
    let now_ms = tx.now.timestamp_millis();
    crate::mesh::dispatch::apply_peer_payload(tx, &request.origin_id, &payload, now_ms)?;
    Ok(Accepted::intent(1, result))
}

/// In-process peer onto another `AkortDaemon` (its own SQLite); can drop acknowledgments after the
/// peer committed to exercise lost-ack reconciliation.
pub struct LoopbackPeer {
    host: Arc<AkortDaemon>,
    drop_acks: AtomicU32,
}

impl LoopbackPeer {
    pub fn new(host: Arc<AkortDaemon>) -> Self {
        Self {
            host,
            drop_acks: AtomicU32::new(0),
        }
    }

    pub fn drop_next_acks(&self, count: u32) {
        self.drop_acks.store(count, Ordering::SeqCst);
    }

    fn lose_ack(&self) -> bool {
        self.drop_acks
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }
}

impl RemotePeer for LoopbackPeer {
    fn environment_id(&self) -> &str {
        self.host.environment_id()
    }

    fn reserve_inference_slot(
        &self,
        reservation: SlotReservation,
    ) -> Io<'_, Result<SlotLease, PeerError>> {
        Box::pin(async move {
            let lease = self
                .host
                .serve_inference_slot(reservation)
                .await
                .map_err(|status| PeerError::Rejected(status.message().to_owned()))?;
            if self.lose_ack() {
                return Err(PeerError::Unreachable("acknowledgment lost".into()));
            }
            Ok(lease)
        })
    }

    fn release_inference_slot(
        &self,
        origin_environment_id: String,
        lease_id: String,
    ) -> Io<'_, Result<(), PeerError>> {
        Box::pin(async move {
            self.host
                .release_served_inference_slot(origin_environment_id, lease_id)
                .await
                .map_err(|status| PeerError::Rejected(status.message().to_owned()))?;
            if self.lose_ack() {
                return Err(PeerError::Unreachable("acknowledgment lost".into()));
            }
            Ok(())
        })
    }

    fn accept_transfer(&self, handoff: v1::Handoff) -> Io<'_, Result<TransferReceipt, PeerError>> {
        Box::pin(async move {
            let receipt = self
                .host
                .accept_inbound_transfer(handoff)
                .await
                .map_err(|status| PeerError::Rejected(status.message().to_owned()))?;
            if self.lose_ack() {
                return Err(PeerError::Unreachable("acknowledgment lost".into()));
            }
            Ok(receipt)
        })
    }
}

impl AkortDaemon {
    pub async fn accept_inbound_transfer(
        &self,
        handoff: v1::Handoff,
    ) -> Result<TransferReceipt, Status> {
        self.host(move |tx| accept_transfer(tx, &handoff))
            .await?
            .map_err(map_issue)
    }

    /// Records the destination's peer-authenticated acceptance that `HandoffMission` requires before retiring the source.
    pub async fn confirm_transfer(
        &self,
        handoff_id: &str,
        peer: &dyn RemotePeer,
    ) -> Result<v1::Handoff, Status> {
        let handoff = self
            .read(|state| state.get::<v1::Handoff>(handoff_id).cloned())
            .ok_or_else(|| Status::not_found("handoff"))?;
        if handoff.state != Some(v1::HandoffState::Preparing as i32)
            || handoff.source_environment_id != self.environment_id()
            || handoff.destination_environment_id != peer.environment_id()
        {
            return Err(Status::failed_precondition(
                IssueCode::GateBlocked.as_str_name(),
            ));
        }
        let mut last_error = None;
        for _ in 0..PEER_ATTEMPTS {
            match peer.accept_transfer(handoff.clone()).await {
                Ok(receipt) => {
                    if !transfer_receipt_matches(&handoff, &receipt) {
                        return Err(Status::failed_precondition(
                            IssueCode::OwnershipUncertain.as_str_name(),
                        ));
                    }
                    let id = handoff_id.to_owned();
                    let sent = handoff.clone();
                    return self
                        .host(move |tx| {
                            let current =
                                tx.get::<v1::Handoff>(&id).cloned().ok_or_else(not_found)?;
                            if current != sent {
                                return Err(revision_conflict(revision(&current.r#ref)));
                            }
                            if !transfer_receipt_matches(&current, &receipt) {
                                return Err(issue(IssueCode::OwnershipUncertain));
                            }
                            let ack = TransferAck {
                                destination_environment_id: receipt.destination_environment_id,
                                preparation_revision: receipt.preparation_revision,
                                checkpoint_id: receipt.checkpoint_ref.id,
                                handoff_fence: receipt.next_epoch,
                            };
                            tx.internal().transfer_acknowledgments.insert(id, ack);
                            Ok(current)
                        })
                        .await?
                        .map_err(map_issue);
                }
                Err(PeerError::Rejected(reason)) => {
                    return Err(Status::failed_precondition(reason));
                }
                Err(error @ PeerError::Unreachable(_)) => last_error = Some(error),
            }
        }
        Err(Status::unavailable(format!(
            "destination transfer acknowledgment required before source retirement: {}",
            last_error.map(|e| e.to_string()).unwrap_or_default()
        )))
    }

    pub async fn serve_inference_slot(
        &self,
        reservation: SlotReservation,
    ) -> Result<SlotLease, Status> {
        self.host(move |tx| reserve_slot(tx, &reservation))
            .await?
            .map_err(map_issue)
    }

    pub async fn release_served_inference_slot(
        &self,
        origin: String,
        lease_id: String,
    ) -> Result<(), Status> {
        self.host(move |tx| {
            tx.sql
                .execute(
                    "UPDATE inference_slot_leases SET state = 'released' WHERE origin_environment_id = ?1 AND lease_id = ?2",
                    params![origin, lease_id],
                )
                .map(|_| ())
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await?
        .map_err(map_issue)
    }

    // No route may use a linked host yet.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn fallback_to_remote_inference(
        &self,
        agent_id: &str,
        ordinal: u64,
        cause: Option<v1::ErrorClass>,
        peer: &dyn RemotePeer,
    ) -> Result<v1::Pin, Status> {
        let agent = agent_id.to_owned();
        let peer_env = peer.environment_id().to_owned();
        let selected = self
            .host(move |tx| {
                let pin = tx.get::<v1::Pin>(&agent).cloned().ok_or_else(not_found)?;
                let execution_env = tx
                    .get::<v1::Agent>(&agent)
                    .map(|a| a.execution_environment_id.clone())
                    .ok_or_else(not_found)?;
                if execution_env != tx.env {
                    return Err(issue(IssueCode::OwnershipUncertain));
                }
                let meta = tx
                    .internal_ref()
                    .agents
                    .get(&agent)
                    .cloned()
                    .unwrap_or_default();
                let policy = meta
                    .policy_id
                    .as_ref()
                    .and_then(|id| tx.get::<v1::FallbackPolicy>(id).cloned())
                    .ok_or_else(invalid)?;
                let candidate = scheduler::policy_routes(tx.state(), &policy)
                    .into_iter()
                    .find(|candidate| candidate.ordinal == ordinal)
                    .ok_or_else(not_found)?;
                let mode = scheduler::validate_route(&candidate.route, &execution_env)?;
                if mode != RouteExecutionMode::RemoteInferenceLocalExecution
                    || candidate.route.environment_id != peer_env
                {
                    return Err(invalid());
                }
                // A retry: the pin of this very route is committed, and only its own intent may still reserve.
                if meta.route_ordinal == ordinal {
                    return match pin.route.as_ref() == Some(&candidate.route) {
                        true => Ok(pin.generation),
                        false => Err(revision_conflict(pin.generation)),
                    };
                }
                if let Some(why) =
                    governance::effort_refusal(tx.state(), &candidate.route, &execution_env)
                {
                    return Err(issue(IssueCode::GateBlocked).with_reason(why));
                }
                let unbound = scheduler::unbound_from_pin(tx, &agent)?.map_err(|bound| {
                    let why = format!("The agent {} on its current account.", bound.reason());
                    issue(IssueCode::OwnershipUncertain).with_reason(&why)
                })?;
                let in_flight = scheduler::InFlight::read(tx, &agent)?;
                let ranked =
                    scheduler::sourced_ranked_accounts(tx, &in_flight, &candidate.route.pool_key)?;
                let account = scheduler::admitted_failover_account(
                    tx,
                    &in_flight,
                    &pin,
                    &candidate.route,
                    ranked,
                    &unbound,
                )?
                .ok_or_else(|| issue(IssueCode::GateBlocked))?;
                let next = scheduler::install_pin(
                    tx,
                    &agent,
                    candidate.route,
                    &account,
                    RouteEventKind::Rollover,
                    cause,
                    "remote_inference_fallback",
                )?;
                enqueue_slot_reservation(tx, &agent, &next);
                if let Some(meta) = tx.internal().agents.get_mut(&agent) {
                    meta.route_ordinal = ordinal;
                }
                Ok(next.generation)
            })
            .await?
            .map_err(map_issue)?;
        self.reserve_slot_of_pin(agent_id, selected, peer).await
    }

    /// Completes the slot-reservation intent committed with the agent's current pin; retries reuse the same key, so a
    /// lost acknowledgment resolves to the lease the peer already granted. Without that intent nothing is reserved.
    pub async fn reserve_pending_inference(
        &self,
        agent_id: &str,
        peer: &dyn RemotePeer,
    ) -> Result<v1::Pin, Status> {
        let generation = self
            .read(|state| state.get::<v1::Pin>(agent_id).map(|pin| pin.generation))
            .ok_or_else(|| Status::not_found("agent has no pin"))?;
        self.reserve_slot_of_pin(agent_id, generation, peer).await
    }

    /// Reserves for pin `generation` and no other: if another pin is current, the peer is not asked, and a slot it granted
    /// meanwhile is released.
    async fn reserve_slot_of_pin(
        &self,
        agent_id: &str,
        generation: u64,
        peer: &dyn RemotePeer,
    ) -> Result<v1::Pin, Status> {
        let (agent, peer_env) = (agent_id.to_owned(), peer.environment_id().to_owned());
        let slot = self
            .host(move |tx| pin_slot(tx, &agent, generation, &peer_env))
            .await?
            .map_err(map_issue)?;
        let reservation = match slot {
            PinSlot::Held(pin) => return Ok(*pin),
            PinSlot::Reserve(reservation) => reservation,
        };
        let mut last_error = None;
        for _ in 0..PEER_ATTEMPTS {
            match peer.reserve_inference_slot(reservation.clone()).await {
                Ok(lease) => {
                    let agent = agent_id.to_owned();
                    let key = reservation.intent_key();
                    let attached = self
                        .host(move |tx| {
                            let current = tx.get::<v1::Pin>(&agent).cloned();
                            let moved_to = current.as_ref().map_or(0, |pin| pin.generation);
                            let Some(mut pin) = current.filter(|pin| pin.generation == generation)
                            else {
                                // Superseded: keep the reservation on its original account until released.
                                if let Some(held) =
                                    tx.internal().inference_reservations.get_mut(&key)
                                {
                                    held.lease_id = Some(lease.lease_id);
                                }
                                return Ok(Err(moved_to));
                            };
                            pin.inference_slot_lease_id = Some(lease.lease_id);
                            tx.put(pin.clone());
                            if let Some(resolved) = close_reservation(tx, &key)? {
                                scheduler::complete_pending_disconnect(tx, &resolved.account_key)?;
                            }
                            scheduler::complete_pending_disconnect(tx, &pin.account_key)?;
                            Ok(Ok(pin))
                        })
                        .await?
                        .map_err(map_issue)?;
                    let current = match attached {
                        Ok(pin) => return Ok(pin),
                        Err(current) => current,
                    };
                    if let Err(error) = self
                        .release_inference_reservation(agent_id, generation, peer)
                        .await
                    {
                        tracing::warn!(
                            code = "inference_slot_not_released",
                            agent_id,
                            pin_generation = generation,
                            %error,
                            "the slot of a replaced pin stays held until its reservation is released"
                        );
                    }
                    return Err(map_issue(revision_conflict(current)));
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(Status::unavailable(format!(
            "inference slot reservation held for reconciliation: {}",
            last_error.map(|e| e.to_string()).unwrap_or_default()
        )))
    }

    /// Resolves a superseded reservation: learns and releases its peer lease, then frees its original account.
    pub async fn release_inference_reservation(
        &self,
        agent_id: &str,
        pin_generation: u64,
        peer: &dyn RemotePeer,
    ) -> Result<(), Status> {
        let found = self.read(|state| {
            let current = state.get::<v1::Pin>(agent_id).map(|pin| pin.generation);
            let held = state
                .internal
                .inference_reservations
                .iter()
                .find(|(_, r)| r.agent_id == agent_id && r.pin_generation == pin_generation)
                .map(|(key, r)| (key.clone(), r.clone()));
            (current, held)
        });
        let (current, Some((key, held))) = found else {
            return Ok(());
        };
        if current == Some(pin_generation) {
            return Err(Status::failed_precondition(
                IssueCode::GateBlocked.as_str_name(),
            ));
        }
        let origin = self.environment_id().to_owned();
        let lease_id = match held.lease_id {
            Some(lease_id) => lease_id,
            None => {
                let reservation = SlotReservation {
                    origin_environment_id: origin.clone(),
                    agent_id: held.agent_id.clone(),
                    turn_id: held.turn_id.clone(),
                    pin_generation,
                };
                peer.reserve_inference_slot(reservation)
                    .await
                    .map_err(|error| Status::unavailable(error.to_string()))?
                    .lease_id
            }
        };
        peer.release_inference_slot(origin, lease_id)
            .await
            .map_err(|error| Status::unavailable(error.to_string()))?;
        self.host(move |tx| {
            if let Some(released) = close_reservation(tx, &key)? {
                scheduler::complete_pending_disconnect(tx, &released.account_key)?;
            }
            Ok(())
        })
        .await?
        .map_err(map_issue)
    }

    /// Returns inference to the primary route and releases the remote slot idempotently; ownership,
    /// worktree and the handoff fence are untouched.
    pub async fn failback_from_remote(
        &self,
        agent_id: &str,
        peer: &dyn RemotePeer,
    ) -> Result<v1::Pin, Status> {
        let agent = agent_id.to_owned();
        let (pin, lease) = self
            .host(move |tx| {
                let lease = tx
                    .get::<v1::Pin>(&agent)
                    .and_then(|pin| pin.inference_slot_lease_id.clone());
                let generation = tx
                    .get::<v1::Pin>(&agent)
                    .map(|p| p.generation)
                    .ok_or_else(not_found)?;
                let request = v1::FailbackRequest {
                    meta: Some(v1::CommandMeta {
                        target: Some(v1::Target {
                            environment_id: tx.env.to_owned(),
                            entity_id: Some(agent.clone()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    pin_generation: generation,
                };
                scheduler::failback(tx, &request)?;
                let pin = tx.get::<v1::Pin>(&agent).cloned().ok_or_else(not_found)?;
                Ok((pin, lease))
            })
            .await?
            .map_err(map_issue)?;
        if let Some(lease_id) = lease {
            let mut released = false;
            for _ in 0..PEER_ATTEMPTS {
                if peer
                    .release_inference_slot(self.environment_id().to_owned(), lease_id.clone())
                    .await
                    .is_ok()
                {
                    released = true;
                    break;
                }
            }
            if released {
                let key = format!("inference-release:{lease_id}");
                self.host(move |tx| mark_intent_done(tx, &key))
                    .await?
                    .map_err(map_issue)?;
            }
        }
        Ok(pin)
    }

    pub async fn apply_tool_proposal(
        &self,
        call: ToolCall,
        executor: &dyn ToolExecutor,
    ) -> Result<ToolOutcome, Status> {
        let claim = call.clone();
        let decision = self
            .host(move |tx| {
                let agent = tx.get::<v1::Agent>(&claim.agent_id).ok_or_else(not_found)?;
                let mission_id = tx
                    .internal_ref()
                    .agents
                    .get(&claim.agent_id)
                    .map(|meta| meta.mission_id.clone())
                    .ok_or_else(not_found)?;
                let mission_meta = tx
                    .internal_ref()
                    .missions
                    .get(&mission_id)
                    .ok_or_else(not_found)?;
                if claim.owner_epoch == 0 || claim.owner_epoch != mission_meta.owner_epoch {
                    return Err(revision_conflict(mission_meta.owner_epoch));
                }
                if mission_meta.owner_environment_id != tx.env
                    || agent.execution_environment_id != tx.env
                {
                    return Err(issue(IssueCode::OwnershipUncertain));
                }
                let reused: Option<String> = tx
                    .sql
                    .query_row(
                        "SELECT outcome FROM tool_results WHERE turn_id = ?1 AND call_id = ?2",
                        params![claim.turn_id, claim.call_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|_| issue(IssueCode::Unsupported))?;
                if let Some(outcome) = reused {
                    return Ok(Some(ToolOutcome::Reused(outcome)));
                }
                let key = format!("tool:{}:{}", claim.turn_id, claim.call_id);
                let claimed: Option<String> = tx
                    .sql
                    .query_row("SELECT state FROM effect_ledger WHERE effect_key = ?1", params![key], |row| row.get(0))
                    .optional()
                    .map_err(|_| issue(IssueCode::Unsupported))?;
                if claimed.is_some() {
                    return Ok(Some(ToolOutcome::Held));
                }
                tx.sql
                    .execute(
                        "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor) VALUES (?1, ?2, 'agents', ?3, ?4, 'claimed', ?5)",
                        params![key, mission_id, claim.agent_id, claim.owner_epoch as i64, tx.next_cursor as i64],
                    )
                    .map_err(|_| issue(IssueCode::Unsupported))?;
                Ok(None)
            })
            .await?
            .map_err(map_issue)?;
        if let Some(outcome) = decision {
            return Ok(outcome);
        }
        let result = executor.execute(call.clone()).await;
        let outcome = match &result {
            Ok(output) => format!("ok:{output}"),
            Err(error) => format!("err:{error}"),
        };
        let settled = outcome.clone();
        self.host(move |tx| {
            let mission_id = tx
                .internal_ref()
                .agents
                .get(&call.agent_id)
                .map(|meta| meta.mission_id.clone())
                .ok_or_else(not_found)?;
            let mission_meta = tx
                .internal_ref()
                .missions
                .get(&mission_id)
                .ok_or_else(not_found)?;
            if call.owner_epoch != mission_meta.owner_epoch {
                return Err(revision_conflict(mission_meta.owner_epoch));
            }
            if mission_meta.owner_environment_id != tx.env {
                return Err(issue(IssueCode::OwnershipUncertain));
            }
            let generation = tx.get::<v1::Pin>(&call.agent_id).map(|pin| pin.generation).unwrap_or_default();
            let key = format!("tool:{}:{}", call.turn_id, call.call_id);
            tx.sql
                .execute(
                    "INSERT INTO tool_results (turn_id, call_id, agent_id, tool_key, executed_on, outcome, pin_generation, committed_cursor) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![call.turn_id, call.call_id, call.agent_id, call.tool_key, tx.env, settled, generation as i64, tx.next_cursor as i64],
                )
                .map_err(|_| issue(IssueCode::Unsupported))?;
            let updated = tx
                .sql
                .execute(
                    "UPDATE effect_ledger SET state = 'settled', outcome = ?2, settled_cursor = ?3 WHERE effect_key = ?1 AND claim_generation = ?4",
                    params![key, settled, tx.next_cursor as i64, call.owner_epoch as i64],
                )
                .map_err(|_| issue(IssueCode::Unsupported))?;
            if updated == 0 {
                return Err(revision_conflict(mission_meta.owner_epoch));
            }
            if let Some(mut agent) = tx.get::<v1::Agent>(&call.agent_id).cloned() {
                bump(&mut agent.r#ref);
                tx.put(agent);
            }
            Ok(())
        })
        .await?
        .map_err(map_issue)?;
        Ok(ToolOutcome::Executed(outcome))
    }
}

#[cfg(test)]
mod tests;
