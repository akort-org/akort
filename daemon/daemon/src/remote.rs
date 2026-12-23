//! Sovereign federation: environment registry over Local/LAN/Tailscale/SSH/self-hosted relay routes,
//! device pairing, peer receipts, fenced `HandoffMission`, and remote-inference slot leases that never
//! move execution authority off the origin host.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use akort_proto::v1;
use akort_proto::v1::{IssueCode, RouteEventKind, RouteExecutionMode};
use rusqlite::{OptionalExtension, params};
use tonic::Status;

use crate::Io;
use crate::clock::ts;
use crate::daemon::AkortDaemon;
use crate::error::{invalid, issue, not_found, revision_conflict};
use crate::mission::{bump, pause_phase, required, revision, target};
use crate::scheduler;
use crate::state::{InferenceReservation, MissionMeta, PairingCode, TransferAck, agent_state};
use crate::storage::{Accepted, Decision, Tx, blob_payload};

pub const ROUTE_KINDS: &[(&str, v1::ConnectionRouteKind)] = &[
    ("local", v1::ConnectionRouteKind::Local),
    ("lan", v1::ConnectionRouteKind::Lan),
    ("tailscale", v1::ConnectionRouteKind::Tailscale),
    ("ssh", v1::ConnectionRouteKind::Ssh),
    (
        "self_hosted_relay",
        v1::ConnectionRouteKind::SelfHostedRelay,
    ),
];
pub const PAIRING_CODE_TTL_MS: i64 = 10 * 60 * 1000;
pub const INFERENCE_SLOT_RESOURCE: &str = "inference-slots";
const DEFAULT_INFERENCE_SLOTS: u32 = 4;
const PEER_ATTEMPTS: usize = 3;

fn upsert_route(
    tx: &mut Tx,
    environment_id: &str,
    kind: v1::ConnectionRouteKind,
    kind_key: &str,
    address: &str,
) -> v1::Ref {
    let id = format!("route-{environment_id}-{kind_key}");
    let route = v1::ConnectionRoute {
        r#ref: Some(tx.make_ref("routes", &id, 1)),
        environment_id: environment_id.to_owned(),
        kind: Some(kind as i32),
        address: address.to_owned(),
        preferred: true,
        last_ok: Some(ts(tx.now)),
        tls_spki_sha256: None,
        next_spki_sha256: None,
        public_risk_acknowledged: false,
        coordination_url: None,
    };
    let reference = route.r#ref.clone().unwrap_or_default();
    tx.put(route);
    reference
}

/// Boot: make sure this host's own Environment and Local route exist (no writes if unchanged).
pub(crate) fn register_self(tx: &mut Tx, name: &str) -> Result<(), crate::error::Rejection> {
    let env = tx.env.to_owned();
    if tx.get::<v1::Environment>(&env).is_some() {
        return Ok(());
    }
    let route_ref = upsert_route(
        tx,
        &env,
        v1::ConnectionRouteKind::Local,
        "local",
        "loopback",
    );
    let environment = v1::Environment {
        r#ref: Some(tx.make_ref("environments", &env, 1)),
        name: name.to_owned(),
        route_ref: Some(route_ref),
        last_contact: Some(ts(tx.now)),
        latency_ms: Some(0),
        ..Default::default()
    };
    tx.put(environment);
    Ok(())
}

pub(crate) fn link_environment(tx: &mut Tx, request: &v1::LinkEnvironmentRequest) -> Decision {
    let route = request.route_ref.clone().ok_or_else(invalid)?;
    let (kind_key, kind) = ROUTE_KINDS
        .iter()
        .find(|(key, _)| *key == route.kind)
        .copied()
        .ok_or_else(invalid)?;
    if route.environment_id.is_empty() || route.id.is_empty() {
        return Err(invalid());
    }
    let route_ref = upsert_route(tx, &route.environment_id, kind, kind_key, &route.id);
    let mut environment = tx
        .get::<v1::Environment>(&route.environment_id)
        .cloned()
        .unwrap_or_else(|| v1::Environment {
            r#ref: Some(tx.make_ref("environments", &route.environment_id, 0)),
            name: route.environment_id.clone(),
            ..Default::default()
        });
    environment.route_ref = Some(route_ref);
    environment.stale_since = None;
    environment.last_contact = Some(ts(tx.now));
    let rev = bump(&mut environment.r#ref);
    let result = environment.r#ref.clone();
    tx.put(environment);
    crate::mission::reconcile_pause_pending(tx);
    Ok(Accepted::completed(rev, result))
}

pub(crate) fn mark_host_unreachable(
    tx: &mut Tx,
    environment_id: &str,
) -> Result<v1::Environment, crate::error::Rejection> {
    let mut env = tx
        .get::<v1::Environment>(environment_id)
        .cloned()
        .ok_or_else(not_found)?;
    env.stale_since = Some(ts(tx.now));
    bump(&mut env.r#ref);
    tx.put(env.clone());
    Ok(env)
}

pub(crate) fn mark_host_reachable(
    tx: &mut Tx,
    environment_id: &str,
) -> Result<Vec<v1::Mission>, crate::error::Rejection> {
    let mut env = tx
        .get::<v1::Environment>(environment_id)
        .cloned()
        .ok_or_else(not_found)?;
    env.stale_since = None;
    env.last_contact = Some(ts(tx.now));
    bump(&mut env.r#ref);
    tx.put(env);
    Ok(crate::mission::reconcile_pause_pending(tx))
}

pub(crate) fn unlink_environment(tx: &mut Tx, request: &v1::UnlinkEnvironmentRequest) -> Decision {
    let environment_id = required(target(&request.meta)?.entity_id.as_ref())?;
    if environment_id == tx.env {
        return Err(invalid());
    }
    let environment = tx
        .get::<v1::Environment>(&environment_id)
        .cloned()
        .ok_or_else(not_found)?;
    let live_work = tx
        .rows::<v1::Agent>()
        .values()
        .filter(|agent| {
            agent.execution_environment_id == environment_id
                && !matches!(
                    agent_state(agent),
                    Some(v1::AgentState::Done | v1::AgentState::Failed | v1::AgentState::Stopped)
                )
        })
        .count() as u64;
    if live_work > 0 {
        return Err(issue(IssueCode::OwnershipUncertain).with_count(live_work));
    }
    let routes: Vec<String> = tx
        .rows::<v1::ConnectionRoute>()
        .iter()
        .filter(|(_, route)| route.environment_id == environment_id)
        .map(|(key, _)| key.clone())
        .collect();
    for key in routes {
        tx.remove::<v1::ConnectionRoute>(&key);
    }
    tx.remove::<v1::Environment>(&environment_id);
    Ok(Accepted::completed(
        revision(&environment.r#ref) + 1,
        environment.r#ref,
    ))
}

pub(crate) fn is_reserved_device_id(device_id: &str) -> bool {
    let lower = device_id.to_ascii_lowercase();
    matches!(lower.as_str(), "desktop-local" | "local" | "owner" | "host")
        || lower.starts_with("agent-")
        || lower.starts_with("agent:")
        || lower.starts_with(crate::mesh::PEER_DEVICE_PREFIX)
}

/// Shared by legacy and S2 pairing: neither may shadow a live device, legacy credential or mesh key row.
pub(crate) fn ensure_device_pairable(
    tx: &Tx,
    device_id: &str,
) -> Result<(), crate::error::Rejection> {
    if device_id.trim().is_empty() || device_id == tx.device || is_reserved_device_id(device_id) {
        return Err(invalid());
    }
    let has_mesh_key: bool = tx
        .sql
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM device_keys WHERE device_id = ?1)",
            params![device_id],
            |row| row.get(0),
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if has_mesh_key {
        return Err(issue(IssueCode::RevisionConflict));
    }
    let requires_repair = tx
        .internal_ref()
        .devices_requiring_repair
        .contains(device_id);
    if let Some(existing) = tx.get::<v1::Device>(device_id)
        && !existing.revoked
        && !requires_repair
    {
        return Err(crate::error::conflict_with(
            IssueCode::RevisionConflict,
            existing.r#ref.clone().unwrap_or_default(),
        ));
    }
    if tx.internal_ref().device_credentials.contains_key(device_id)
        && !tx
            .get::<v1::Device>(device_id)
            .is_some_and(|device| device.revoked)
    {
        return Err(issue(IssueCode::RevisionConflict));
    }
    Ok(())
}

/// Legacy bearer pairing is local-owner only; remote devices pair through S2 (`mesh::pairing`).
fn ensure_local_owner(tx: &Tx) -> Result<(), crate::error::Rejection> {
    match tx.actor == "owner" {
        true => Ok(()),
        false => Err(issue(IssueCode::PermissionDenied)),
    }
}

pub(crate) fn begin_pairing(tx: &mut Tx, request: &v1::BeginPairingRequest) -> Decision {
    ensure_local_owner(tx)?;
    let identity = request.identity.clone().ok_or_else(invalid)?;
    ensure_device_pairable(tx, &identity.device_id)?;
    let code = tx.next_id("pair");
    let expires = tx.now.timestamp_millis() + PAIRING_CODE_TTL_MS;
    tx.internal().pairing_codes.insert(
        code.clone(),
        PairingCode {
            device_id: identity.device_id,
            expires_at_ms: expires,
        },
    );
    Ok(Accepted::completed(
        1,
        Some(tx.make_ref("pairing_codes", &code, 1)),
    ))
}

pub(crate) fn pair_device(tx: &mut Tx, request: &v1::PairDeviceRequest) -> Decision {
    ensure_local_owner(tx)?;
    let code = request.code_ref.clone().ok_or_else(invalid)?;
    let identity = request.identity.clone().ok_or_else(invalid)?;
    ensure_device_pairable(tx, &identity.device_id)?;
    let now = tx.now.timestamp_millis();
    let pending = tx
        .internal()
        .pairing_codes
        .remove(&code.id)
        .ok_or_else(not_found)?;
    if pending.expires_at_ms < now || pending.device_id != identity.device_id {
        return Err(issue(IssueCode::PermissionDenied));
    }
    if identity.public_key.is_empty() {
        return Err(invalid());
    }
    let rev = tx
        .get::<v1::Device>(&identity.device_id)
        .map(|existing| revision(&existing.r#ref))
        .unwrap_or(0)
        + 1;
    let credential = crate::daemon::credential_digest(&identity.device_id, &identity.public_key);
    let internal = tx.internal();
    internal
        .device_credentials
        .insert(identity.device_id.clone(), credential);
    internal
        .devices_requiring_repair
        .remove(&identity.device_id);
    internal.credential_verifier_version = crate::storage::CREDENTIAL_VERIFIER_VERSION;
    let device = v1::Device {
        r#ref: Some(tx.make_ref("devices", &identity.device_id, rev)),
        label: identity.label,
        principal_id: tx.actor.to_owned(),
        platform_key: identity.platform_key,
        paired_at: Some(ts(tx.now)),
        last_seen: Some(ts(tx.now)),
        revoked: false,
    };
    let result = device.r#ref.clone();
    tx.put(device);
    Ok(Accepted::completed(rev, result))
}

pub(crate) fn revoke_device(tx: &mut Tx, request: &v1::RevokeDeviceRequest) -> Decision {
    let mut device = tx
        .get::<v1::Device>(&request.device_id)
        .cloned()
        .ok_or_else(not_found)?;
    device.revoked = true;
    crate::mesh::revoke_device_key(tx, &request.device_id)?;
    let rev = bump(&mut device.r#ref);
    let result = device.r#ref.clone();
    tx.put(device);
    Ok(Accepted::completed(rev, result))
}

/// The full writer check: addressed to this host, plus [`verify_peer_envelope_signature`].
pub fn verify_peer_envelope(
    tx: &Tx,
    caller: &str,
    request: &v1::DeliverPeerMessageRequest,
) -> Result<(), crate::error::Rejection> {
    let addressed_here = request
        .envelope
        .as_ref()
        .is_some_and(|envelope| envelope.destination_env_id == tx.env);
    if !addressed_here {
        return Err(issue(IssueCode::PermissionDenied));
    }
    verify_peer_envelope_signature(tx.sql, caller, request)
}

/// `caller` is `peer:<origin>` and the envelope is signed by its live pin; policy runs this before receipt replay.
pub fn verify_peer_envelope_signature(
    sql: &rusqlite::Connection,
    caller: &str,
    request: &v1::DeliverPeerMessageRequest,
) -> Result<(), crate::error::Rejection> {
    let denied = || issue(IssueCode::PermissionDenied);
    let envelope = request.envelope.as_ref().ok_or_else(denied)?;
    let peer = format!(
        "{}{}",
        crate::mesh::PEER_DEVICE_PREFIX,
        envelope.origin_env_id
    );
    if caller != peer
        || envelope.origin_env_id != request.origin_id
        || envelope.message_id != request.message_id
    {
        return Err(denied());
    }
    let pinned: Vec<u8> = sql
        .query_row(
            "SELECT ed25519_pub FROM mesh_peer_pins WHERE env_id = ?1 AND revoked = 0",
            params![envelope.origin_env_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?
        .ok_or_else(denied)?;
    let sent_at_ms = envelope
        .sent_at
        .as_ref()
        .and_then(|sent_at| akort_mesh::canon::timestamp_ms(sent_at).ok())
        .ok_or_else(denied)?;
    let message = akort_mesh::canon::peer_envelope(&akort_mesh::canon::PeerEnvelopeFields {
        origin_env_id: &envelope.origin_env_id,
        destination_env_id: &envelope.destination_env_id,
        message_id: &envelope.message_id,
        sent_at_ms,
        payload: &envelope.payload,
    });
    akort_mesh::canon::verify(&pinned, &message, &envelope.origin_ed25519_sig).map_err(|_| denied())
}

/// The inbox key of `(origin_env_id, message_id)`: hex SHA-256 over the length-prefixed pair, so no two pairs collide.
pub fn peer_message_key(origin_env_id: &str, message_id: &str) -> String {
    let mut framed = Vec::with_capacity(16 + origin_env_id.len() + message_id.len());
    for part in [origin_env_id, message_id] {
        framed.extend_from_slice(&(part.len() as u64).to_le_bytes());
        framed.extend_from_slice(part.as_bytes());
    }
    hex::encode(akort_mesh::canon::sha256(&framed))
}

fn peer_message_settled(receipt: &v1::HostReceipt) -> bool {
    receipt.receipt.as_ref().and_then(|inner| inner.phase)
        == Some(v1::ReceiptPhase::Completed as i32)
}

/// Verified peer delivery into the inbox, pending until applied and [`complete_peer_message`] runs.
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
    // Pre-seam deliveries were keyed `origin:message_id` with no digest: unverifiable, so a conflict, never a replay.
    let legacy_id = format!("{}:{}", request.origin_id, request.message_id);
    if tx.get::<v1::HostReceipt>(&legacy_id).is_some() {
        return Err(issue(IssueCode::IdempotencyConflict));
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

/// Marks an applied inbox row Completed under its original ref; idempotent once completed.
pub fn complete_peer_message(tx: &mut Tx, origin_env_id: &str, message_id: &str) -> Decision {
    let id = peer_message_key(origin_env_id, message_id);
    let mut receipt = tx
        .get::<v1::HostReceipt>(&id)
        .cloned()
        .ok_or_else(not_found)?;
    let result = receipt.r#ref.clone();
    if !peer_message_settled(&receipt) {
        if let Some(inner) = receipt.receipt.as_mut() {
            inner.phase = Some(v1::ReceiptPhase::Completed as i32);
        }
        tx.put(receipt);
    }
    Ok(Accepted::completed(1, result))
}

pub const CHECKPOINT_KIND: &str = "checkpoints";
/// Blocker kind naming the destination acknowledgment a handoff still needs before source retirement.
pub const TRANSFER_ACK_KIND: &str = "transfer_acknowledgment";

/// The mission's recorded pause checkpoint as a reference, if the tree is paused on this host.
pub fn mission_checkpoint(state: &crate::state::DaemonState, mission_id: &str) -> Option<v1::Ref> {
    let checkpoint = state
        .internal
        .missions
        .get(mission_id)?
        .checkpoint
        .as_ref()?;
    let env = state
        .get::<v1::Mission>(mission_id)
        .and_then(|mission| mission.r#ref.as_ref())
        .map(|r| r.environment_id.clone())
        .unwrap_or_default();
    Some(v1::Ref {
        kind: CHECKPOINT_KIND.to_owned(),
        id: checkpoint.checkpoint_id.clone(),
        revision: checkpoint.mission_revision,
        environment_id: env,
    })
}

/// Accepts only the checkpoint this host recorded when the mission paused under the current epoch.
fn verify_checkpoint(
    tx: &Tx,
    owner: &MissionMeta,
    reference: &v1::Ref,
) -> Result<(), crate::error::Rejection> {
    let recorded = owner.checkpoint.as_ref().ok_or_else(invalid)?;
    let verified = reference.kind == CHECKPOINT_KIND
        && reference.id == recorded.checkpoint_id
        && reference.revision == recorded.mission_revision
        && (reference.environment_id.is_empty() || reference.environment_id == tx.env)
        && recorded.owner_epoch == owner.owner_epoch;
    if !verified {
        return Err(invalid());
    }
    Ok(())
}

pub(crate) fn prepare_transfer(tx: &mut Tx, request: &v1::PrepareTransferRequest) -> Decision {
    let meta = crate::mission::meta(&request.meta)?;
    let tgt = target(&request.meta)?;
    let mission_id = required(tgt.mission_id.as_ref())?;
    let _mission = tx
        .get::<v1::Mission>(&mission_id)
        .cloned()
        .ok_or_else(not_found)?;
    let transfer = request.transfer_ref.clone().ok_or_else(invalid)?;
    let owner = tx
        .internal_ref()
        .missions
        .get(&mission_id)
        .cloned()
        .unwrap_or_default();
    if owner.owner_environment_id != tx.env {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    verify_checkpoint(tx, &owner, &transfer)?;
    if (tgt.owner_epoch != 0 && tgt.owner_epoch != owner.owner_epoch)
        || (meta.expected_revision != 0 && meta.expected_revision != owner.owner_epoch)
    {
        return Err(revision_conflict(owner.owner_epoch));
    }
    let destination_id = required(tgt.entity_id.as_ref())?;
    if destination_id == tx.env {
        return Err(invalid());
    }
    let destination = tx
        .get::<v1::Environment>(&destination_id)
        .ok_or_else(invalid)?;
    if destination.stale_since.is_some() {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    let next_fence = owner.owner_epoch + 1;
    let id = format!("handoff-{mission_id}-{next_fence}");
    let rev = tx
        .get::<v1::Handoff>(&id)
        .map(|existing| revision(&existing.r#ref))
        .unwrap_or(0)
        + 1;
    let handoff = v1::Handoff {
        r#ref: Some(tx.make_ref("handoffs", &id, rev)),
        mission_id: mission_id.clone(),
        source_environment_id: tx.env.to_owned(),
        destination_environment_id: destination_id,
        handoff_fence: next_fence,
        state: Some(v1::HandoffState::Preparing as i32),
        checkpoint_ref: Some(transfer),
        started_at: Some(ts(tx.now)),
    };
    let result = handoff.r#ref.clone();
    tx.put(handoff);
    tx.internal().transfer_acknowledgments.remove(&id);
    tx.enqueue(
        format!("prepare-transfer:{mission_id}:{next_fence}"),
        "prepare_transfer",
        ("missions", &mission_id),
        Vec::new(),
    );
    Ok(Accepted::intent(rev, result))
}

pub(crate) fn handoff_mission(tx: &mut Tx, request: &v1::HandoffMissionRequest) -> Decision {
    let tgt = target(&request.meta)?;
    let mission_id = required(tgt.mission_id.as_ref())?;
    let mission = tx
        .get::<v1::Mission>(&mission_id)
        .cloned()
        .ok_or_else(not_found)?;
    let checkpoint = request.checkpoint_ref.clone().ok_or_else(invalid)?;
    let owner = tx
        .internal_ref()
        .missions
        .get(&mission_id)
        .cloned()
        .unwrap_or_default();
    verify_checkpoint(tx, &owner, &checkpoint)?;
    if tgt.owner_epoch != 0 && tgt.owner_epoch != owner.owner_epoch {
        return Err(revision_conflict(owner.owner_epoch));
    }
    if request.handoff_fence != owner.owner_epoch + 1 {
        return Err(revision_conflict(owner.owner_epoch));
    }
    if owner.owner_environment_id != tx.env {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    if request.destination_id.is_empty() || request.destination_id == tx.env {
        return Err(invalid());
    }
    let destination = tx
        .get::<v1::Environment>(&request.destination_id)
        .ok_or_else(invalid)?;
    if destination.stale_since.is_some() {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    if pause_phase(&mission) != v1::PausePhase::Paused {
        return Err(issue(IssueCode::GateBlocked));
    }
    let unsettled: i64 = tx
        .sql
        .query_row(
            "SELECT COUNT(*) FROM effect_ledger WHERE mission_id = ?1 AND state = 'claimed'",
            params![mission_id],
            |row| row.get(0),
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if unsettled > 0 {
        return Err(issue(IssueCode::OwnershipUncertain).with_count(unsettled as u64));
    }
    crate::mesh::interlock::ownership_settled(tx, &mission_id, None)?;
    let id = format!("handoff-{mission_id}-{}", request.handoff_fence);
    let mut handoff = tx
        .get::<v1::Handoff>(&id)
        .cloned()
        .ok_or_else(|| issue(IssueCode::GateBlocked))?;
    let prepared_matches = handoff.state == Some(v1::HandoffState::Preparing as i32)
        && handoff.destination_environment_id == request.destination_id
        && handoff.checkpoint_ref.as_ref().is_some_and(|cp| {
            cp.id == checkpoint.id
                && cp.kind == checkpoint.kind
                && cp.revision == checkpoint.revision
        });
    if !prepared_matches {
        return Err(issue(IssueCode::GateBlocked));
    }
    let expected = TransferAck {
        destination_environment_id: request.destination_id.clone(),
        preparation_revision: revision(&handoff.r#ref),
        checkpoint_id: checkpoint.id.clone(),
        handoff_fence: request.handoff_fence,
    };
    if tx.internal_ref().transfer_acknowledgments.get(&id) != Some(&expected) {
        return Err(crate::error::gate_blocked(
            tx.make_ref(TRANSFER_ACK_KIND, &id, revision(&handoff.r#ref)),
            1,
        ));
    }
    tx.internal().transfer_acknowledgments.remove(&id);
    handoff.state = Some(v1::HandoffState::Fenced as i32);
    handoff.checkpoint_ref = Some(checkpoint);
    handoff.started_at = Some(ts(tx.now));
    let rev = bump(&mut handoff.r#ref);
    let result = handoff.r#ref.clone();
    tx.put(handoff);
    let destination_id = request.destination_id.clone();
    let fence = request.handoff_fence;
    if let Some(meta) = tx.internal().missions.get_mut(&mission_id) {
        meta.owner_epoch = fence;
        meta.owner_environment_id = destination_id;
        meta.checkpoint = None;
    }
    mark_intent_done(tx, &format!("prepare-transfer:{mission_id}:{fence}"))?;
    tx.enqueue(
        format!("handoff-grant:{mission_id}:{fence}"),
        "handoff_grant",
        ("missions", &mission_id),
        Vec::new(),
    );
    Ok(Accepted::intent(rev, result))
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SlotReservation {
    pub origin_environment_id: String,
    pub agent_id: String,
    pub turn_id: String,
    pub pin_generation: u64,
}

impl SlotReservation {
    pub fn intent_key(&self) -> String {
        format!(
            "inference-slot:{}:{}:{}",
            self.origin_environment_id, self.turn_id, self.pin_generation
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotLease {
    pub lease_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferReceipt {
    pub transfer_id: String,
    pub destination_environment_id: String,
    pub preparation_revision: u64,
    pub checkpoint_ref: v1::Ref,
    pub next_epoch: u64,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum PeerError {
    #[error("peer unreachable: {0}")]
    Unreachable(String),
    #[error("peer rejected: {0}")]
    Rejected(String),
}

/// Authenticated host-to-host transport for inference slot leases.
pub trait RemotePeer: Send + Sync {
    fn environment_id(&self) -> &str;
    fn reserve_inference_slot(
        &self,
        reservation: SlotReservation,
    ) -> Io<'_, Result<SlotLease, PeerError>>;
    fn release_inference_slot(
        &self,
        origin_environment_id: String,
        lease_id: String,
    ) -> Io<'_, Result<(), PeerError>>;
    /// Destination-side acceptance of a prepared mission transfer.
    fn accept_transfer(&self, handoff: v1::Handoff) -> Io<'_, Result<TransferReceipt, PeerError>>;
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

pub(crate) fn enqueue_slot_reservation(tx: &mut Tx, agent_id: &str, pin: &v1::Pin) {
    let turn_id = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .map(|meta| meta.turn_id.clone())
        .unwrap_or_default();
    let reservation = SlotReservation {
        origin_environment_id: tx.env.to_owned(),
        agent_id: agent_id.to_owned(),
        turn_id: turn_id.clone(),
        pin_generation: pin.generation,
    };
    tx.internal().inference_reservations.insert(
        reservation.intent_key(),
        InferenceReservation {
            agent_id: agent_id.to_owned(),
            turn_id,
            account_key: pin.account_key.clone(),
            pin_generation: pin.generation,
            lease_id: None,
        },
    );
    let payload = serde_json::to_vec(&reservation).unwrap_or_default();
    tx.enqueue(
        reservation.intent_key(),
        "inference_slot_reserve",
        ("agents", agent_id),
        payload,
    );
}

pub(crate) fn enqueue_slot_release(tx: &mut Tx, agent_id: &str, lease_id: &str) {
    tx.enqueue(
        format!("inference-release:{lease_id}"),
        "inference_slot_release",
        ("agents", agent_id),
        agent_id.as_bytes().to_vec(),
    );
}

/// Boot: binds pre-record reservation intents to their pin generation's account; one that does not decode or bind is held for the Owner, still fencing its agent.
pub(crate) fn backfill_reservations(tx: &mut Tx) -> Result<(), crate::error::Rejection> {
    let rows: Vec<(String, String, Option<Vec<u8>>)> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT intent_key, target_id, payload FROM outbox WHERE kind = 'inference_slot_reserve' AND state != 'done'",
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, blob_payload(row, 2)?))
            })
            .map_err(|_| issue(IssueCode::Unsupported))?;
        rows.collect::<Result<_, _>>()
            .map_err(|_| issue(IssueCode::Unsupported))?
    };
    for (key, target_id, payload) in rows {
        if tx.internal_ref().inference_reservations.contains_key(&key) {
            continue;
        }
        let decoded = payload
            .and_then(|bytes| serde_json::from_slice::<SlotReservation>(&bytes).ok())
            .map(|r| (r.agent_id, r.turn_id, r.pin_generation));
        let readable = decoded.is_some();
        let Some((agent_id, turn_id, pin_generation)) =
            decoded.or_else(|| reservation_identity(tx.env, &key, target_id))
        else {
            hold_reservation(tx, key, "unreadable inference slot reservation");
            continue;
        };
        let account_key = tx
            .rows::<v1::RouteEvent>()
            .values()
            .find(|event| {
                event.agent_id == agent_id
                    && event.pin_generation == pin_generation
                    && !event.to_account_key.is_empty()
            })
            .map(|event| event.to_account_key.clone());
        let reason = match (readable, &account_key) {
            (true, Some(_)) => None,
            (true, None) => Some("inference slot reservation binds no account"),
            (false, _) => Some("unreadable inference slot reservation"),
        };
        tx.internal().inference_reservations.insert(
            key.clone(),
            InferenceReservation {
                agent_id,
                turn_id,
                account_key: account_key.unwrap_or_default(),
                pin_generation,
                lease_id: None,
            },
        );
        if let Some(reason) = reason {
            hold_reservation(tx, key, reason);
        }
    }
    Ok(())
}

/// The agent, turn and pin generation an unreadable row still names: its target and the parts of its intent key.
fn reservation_identity(env: &str, key: &str, agent_id: String) -> Option<(String, String, u64)> {
    let rest = key
        .strip_prefix("inference-slot:")?
        .strip_prefix(env)?
        .strip_prefix(':')?;
    let (turn_id, generation) = rest.rsplit_once(':')?;
    Some((agent_id, turn_id.to_owned(), generation.parse().ok()?))
}

fn hold_reservation(tx: &mut Tx, key: String, reason: &str) {
    tracing::warn!(intent_key = %key, reason, "inference slot reservation held for the Owner");
    tx.internal()
        .uncertain_outbox_intents
        .insert(key, reason.to_owned());
}

/// Retires a reservation intent and its in-memory fence, held or not.
fn close_reservation(
    tx: &mut Tx,
    key: &str,
) -> Result<Option<InferenceReservation>, crate::error::Rejection> {
    mark_intent_done(tx, key)?;
    tx.internal().uncertain_outbox_intents.remove(key);
    Ok(tx.internal().inference_reservations.remove(key))
}

fn mark_intent_done(tx: &Tx, key: &str) -> Result<(), crate::error::Rejection> {
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1",
            params![key],
        )
        .map(|_| ())
        .map_err(|_| issue(IssueCode::Unsupported))
}

/// Inference host side: one lease per (origin, turn, pin generation); repeats return the same lease.
fn reserve_slot(
    tx: &mut Tx,
    reservation: &SlotReservation,
) -> Result<SlotLease, crate::error::Rejection> {
    let existing: Option<String> = tx
        .sql
        .query_row(
            "SELECT lease_id FROM inference_slot_leases WHERE origin_environment_id = ?1 AND turn_id = ?2 AND pin_generation = ?3",
            params![reservation.origin_environment_id, reservation.turn_id, reservation.pin_generation as i64],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if let Some(lease_id) = existing {
        return Ok(SlotLease { lease_id });
    }
    if tx
        .get::<v1::Environment>(&reservation.origin_environment_id)
        .is_none()
    {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let capacity = tx
        .internal_ref()
        .resources
        .get(INFERENCE_SLOT_RESOURCE)
        .map(|meta| meta.capacity)
        .unwrap_or(DEFAULT_INFERENCE_SLOTS);
    let reserved: i64 = tx
        .sql
        .query_row(
            "SELECT COUNT(*) FROM inference_slot_leases WHERE state = 'reserved'",
            [],
            |row| row.get(0),
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    if reserved as u32 >= capacity {
        return Err(issue(IssueCode::GateBlocked));
    }
    let lease_id = format!(
        "slot-{}-{}-{}",
        reservation.origin_environment_id, reservation.turn_id, reservation.pin_generation
    );
    tx.sql
        .execute(
            "INSERT INTO inference_slot_leases (origin_environment_id, turn_id, pin_generation, lease_id, state, reserved_cursor) VALUES (?1, ?2, ?3, ?4, 'reserved', ?5)",
            params![
                reservation.origin_environment_id,
                reservation.turn_id,
                reservation.pin_generation as i64,
                lease_id,
                tx.next_cursor as i64
            ],
        )
        .map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(SlotLease { lease_id })
}

#[derive(Debug, Clone)]
pub struct ToolCall {
    pub agent_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub tool_key: String,
    pub arguments: String,
    pub owner_epoch: u64,
}

/// Executes a tool on the origin host's worktree; only reached after the origin claimed the call.
pub trait ToolExecutor: Send + Sync {
    fn execute(&self, call: ToolCall) -> Io<'_, Result<String, String>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolOutcome {
    Executed(String),
    /// Already committed under the stable (turn, call) key: reused, never rerun.
    Reused(String),
    /// Claimed but unsettled (or ambiguous): held for reconciliation instead of re-dispatching.
    Held,
}

use crate::error::issue_status as map_issue;

/// Destination side: one receipt per transfer, bound to its latest preparation (revision, checkpoint, fence).
fn accept_transfer(
    tx: &mut Tx,
    handoff: &v1::Handoff,
) -> Result<TransferReceipt, crate::error::Rejection> {
    let handoff_id = crate::state::ref_id(&handoff.r#ref);
    if handoff_id.is_empty() || handoff.destination_environment_id != tx.env {
        return Err(issue(IssueCode::PermissionDenied));
    }
    if tx
        .get::<v1::Environment>(&handoff.source_environment_id)
        .is_none()
    {
        return Err(issue(IssueCode::PermissionDenied));
    }
    let preparation = revision(&handoff.r#ref);
    let checkpoint = handoff
        .checkpoint_ref
        .clone()
        .filter(|cp| !cp.id.is_empty())
        .ok_or_else(invalid)?;
    if preparation == 0 || handoff.handoff_fence == 0 {
        return Err(invalid());
    }
    let binding = v1::Target {
        environment_id: handoff.source_environment_id.clone(),
        mission_id: Some(handoff.mission_id.clone()),
        entity_id: Some(handoff_id.clone()),
        owner_epoch: handoff.handoff_fence,
        ..Default::default()
    };
    let transfer_receipt = TransferReceipt {
        transfer_id: handoff_id.clone(),
        destination_environment_id: tx.env.to_owned(),
        preparation_revision: preparation,
        checkpoint_ref: checkpoint.clone(),
        next_epoch: handoff.handoff_fence,
    };
    let id = format!("{}:transfer:{handoff_id}", handoff.source_environment_id);
    let mut receipt_ref = tx.make_ref("host_receipts", &id, 1);
    if let Some(existing) = tx.get::<v1::HostReceipt>(&id) {
        let prior = existing.receipt.clone().unwrap_or_default();
        if prior.revision == preparation
            && prior.result.as_ref() == Some(&checkpoint)
            && prior.target.as_ref() == Some(&binding)
        {
            return Ok(transfer_receipt);
        }
        if prior.revision >= preparation {
            return Err(revision_conflict(prior.revision));
        }
        receipt_ref.revision = revision(&existing.r#ref) + 1;
    }
    let receipt = v1::HostReceipt {
        r#ref: Some(receipt_ref),
        origin_environment_id: handoff.source_environment_id.clone(),
        message_id: format!("transfer:{handoff_id}"),
        payload_sha256: Vec::new(),
        receipt: Some(v1::Receipt {
            client_request_id: format!("transfer:{handoff_id}"),
            target: Some(binding),
            phase: Some(v1::ReceiptPhase::Completed as i32),
            revision: preparation,
            result: Some(checkpoint),
            ..Default::default()
        }),
    };
    tx.put(receipt);
    Ok(transfer_receipt)
}

fn transfer_receipt_matches(handoff: &v1::Handoff, receipt: &TransferReceipt) -> bool {
    let handoff_id = crate::state::ref_id(&handoff.r#ref);
    let preparation_revision = revision(&handoff.r#ref);
    let Some(checkpoint) = handoff.checkpoint_ref.as_ref() else {
        return false;
    };
    !handoff_id.is_empty()
        && receipt.transfer_id == handoff_id
        && receipt.destination_environment_id == handoff.destination_environment_id
        && receipt.preparation_revision == preparation_revision
        && receipt.checkpoint_ref == *checkpoint
        && receipt.next_epoch == handoff.handoff_fence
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

    /// Moves the agent's inference to chain entry `ordinal` on `peer` while this host keeps execution,
    /// tools, worktree and the WAL ledger. The reservation intent commits before anything is sent.
    pub async fn fallback_to_remote_inference(
        &self,
        agent_id: &str,
        ordinal: u64,
        cause: Option<v1::ErrorClass>,
        peer: &dyn RemotePeer,
    ) -> Result<v1::Pin, Status> {
        let agent = agent_id.to_owned();
        let peer_env = peer.environment_id().to_owned();
        self.host(move |tx| {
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
            if meta.route_ordinal == ordinal {
                return Ok(pin);
            }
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
            let ranked = scheduler::ranked_accounts(
                tx.state(),
                &candidate.route.pool_key,
                tx.now.timestamp_millis(),
            );
            let account = scheduler::admitted_account(tx, &pin, &candidate.route, ranked)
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
            Ok(next)
        })
        .await?
        .map_err(map_issue)?;
        self.reserve_pending_inference(agent_id, peer).await
    }

    /// Completes a committed slot-reservation intent; retries reuse the same key, so a lost
    /// acknowledgment resolves to the lease the peer already granted.
    pub async fn reserve_pending_inference(
        &self,
        agent_id: &str,
        peer: &dyn RemotePeer,
    ) -> Result<v1::Pin, Status> {
        let pin = self
            .read(|state| state.get::<v1::Pin>(agent_id).cloned())
            .ok_or_else(|| Status::not_found("agent has no pin"))?;
        if pin.inference_slot_lease_id.is_some() {
            return Ok(pin);
        }
        let turn_id = self
            .read(|state| {
                state
                    .internal
                    .agents
                    .get(agent_id)
                    .map(|meta| meta.turn_id.clone())
            })
            .unwrap_or_default();
        let reservation = SlotReservation {
            origin_environment_id: self.environment_id().to_owned(),
            agent_id: agent_id.to_owned(),
            turn_id,
            pin_generation: pin.generation,
        };
        let mut last_error = None;
        for _ in 0..PEER_ATTEMPTS {
            match peer.reserve_inference_slot(reservation.clone()).await {
                Ok(lease) => {
                    let agent = agent_id.to_owned();
                    let key = reservation.intent_key();
                    let generation = reservation.pin_generation;
                    let attached = self
                        .host(move |tx| {
                            let mut pin =
                                tx.get::<v1::Pin>(&agent).cloned().ok_or_else(not_found)?;
                            if pin.generation != generation {
                                // Superseded: keep the reservation on its original account until released.
                                if let Some(held) =
                                    tx.internal().inference_reservations.get_mut(&key)
                                {
                                    held.lease_id = Some(lease.lease_id);
                                }
                                return Ok(Err(pin.generation));
                            }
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
                    return attached.map_err(|current| map_issue(revision_conflict(current)));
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

pub fn mission_owner_epoch(
    state: &crate::state::DaemonState,
    mission_id: &str,
) -> Option<(u64, String)> {
    state
        .internal
        .missions
        .get(mission_id)
        .map(|meta| (meta.owner_epoch, meta.owner_environment_id.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEER_ENV: &str = "env-peer";
    const PEER: &str = "peer:env-peer";

    struct TempDir(std::path::PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn legacy_transfer_receipt(tx: &mut Tx, id: &str, message_id: &str) {
        let receipt = v1::HostReceipt {
            r#ref: Some(tx.make_ref("host_receipts", id, 1)),
            origin_environment_id: PEER_ENV.into(),
            message_id: message_id.into(),
            payload_sha256: Vec::new(),
            receipt: Some(v1::Receipt {
                client_request_id: message_id.into(),
                phase: Some(v1::ReceiptPhase::Completed as i32),
                revision: 1,
                ..Default::default()
            }),
        };
        tx.put(receipt);
    }

    fn signed_delivery(
        key: &ed25519_dalek::SigningKey,
        here: &str,
        message_id: &str,
        payload: Vec<u8>,
    ) -> v1::DeliverPeerMessageRequest {
        let sent_at_ms = 1_700_000_000_000;
        let signature = akort_mesh::canon::sign(
            key,
            &akort_mesh::canon::peer_envelope(&akort_mesh::canon::PeerEnvelopeFields {
                origin_env_id: PEER_ENV,
                destination_env_id: here,
                message_id,
                sent_at_ms,
                payload: &payload,
            }),
        );
        v1::DeliverPeerMessageRequest {
            origin_id: PEER_ENV.into(),
            message_id: message_id.into(),
            payload_ref: Some(v1::Ref {
                kind: "peer_payloads".into(),
                id: message_id.into(),
                ..Default::default()
            }),
            envelope: Some(v1::PeerEnvelope {
                origin_env_id: PEER_ENV.into(),
                destination_env_id: here.into(),
                message_id: message_id.into(),
                sent_at: akort_mesh::canon::timestamp_from_ms(sent_at_ms).ok(),
                payload,
                origin_ed25519_sig: signature.to_vec(),
            }),
            ..Default::default()
        }
    }

    fn peer_pin(key: &ed25519_dalek::SigningKey) -> crate::mesh::PeerPin {
        crate::mesh::PeerPin {
            env_id: PEER_ENV.into(),
            ed25519_pub: key.verifying_key().to_bytes(),
            noise_x25519_pub: [5; 32],
            sealing_x25519_pub: [6; 32],
            revoked: false,
        }
    }

    fn cancel_ack(dispatch_id: &str) -> Vec<u8> {
        prost::Message::encode_to_vec(&v1::PeerPayload {
            kind: Some(v1::peer_payload::Kind::CancelAck(v1::CancelAck {
                dispatch_id: dispatch_id.into(),
                dispatch_fence: 1,
                exit_proven: true,
                owner_epoch: 1,
                ..Default::default()
            })),
        })
    }

    fn dispatch_state(tx: &Tx, dispatch_id: &str) -> String {
        tx.sql()
            .query_row(
                "SELECT state FROM remote_dispatches WHERE dispatch_id = ?1",
                params![dispatch_id],
                |row| row.get(0),
            )
            .expect("dispatch row")
    }

    /// CancelAck applies inside the inbox writer tx: once on first delivery, never on replay,
    /// and a failed apply leaves no receipt behind.
    #[tokio::test]
    async fn a_delivered_cancel_ack_applies_once_and_a_failed_apply_writes_no_receipt() {
        let dir = TempDir(
            std::env::temp_dir().join(format!("akort-remote-cancel-ack-{}", std::process::id())),
        );
        let daemon = crate::AkortDaemon::open(crate::DaemonConfig::new(&dir.0)).expect("open");
        let key = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        let here = daemon.environment_id().to_owned();
        let pin = peer_pin(&key);
        daemon
            .host(move |tx| {
                crate::mesh::pin_peer(tx, &pin, 0)?;
                tx.sql()
                    .execute(
                        "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id,
                           peer_env_id, owner_epoch, dispatch_fence, base_sha, dispatched_sha,
                           lease_expires_at, state, cancel_requested, updated_cursor)
                         VALUES ('d1', 'm1', 'l1', 'a1', ?1, 1, 1, 'base', 'tip', 0,
                           'running', 0, 0)",
                        params![PEER_ENV],
                    )
                    .map_err(|_| invalid())?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed");

        let deliver = |request: v1::DeliverPeerMessageRequest| {
            daemon.host(move |tx| {
                tx.actor = PEER;
                tx.device = PEER;
                deliver_peer_message(tx, &request)?;
                Ok(dispatch_state(tx, "d1"))
            })
        };
        let ack = signed_delivery(&key, &here, "m-ack", cancel_ack("d1"));
        let state = deliver(ack.clone()).await.expect("host").expect("deliver");
        assert_eq!(
            state, "failed",
            "an exit-proven ack on an uncancelled running dispatch fails it, in the inbox tx"
        );
        let state = deliver(ack.clone()).await.expect("host").expect("replay");
        assert_eq!(state, "failed", "a replay leaves the state unchanged");

        // Undo the effect by hand: a replay that re-applied would move it again.
        daemon
            .host(|tx| {
                tx.sql()
                    .execute(
                        "UPDATE remote_dispatches SET state = 'running' WHERE dispatch_id = 'd1'",
                        [],
                    )
                    .map_err(|_| invalid())?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("reset");
        let state = deliver(ack).await.expect("host").expect("replay");
        assert_eq!(state, "running", "a replay never re-applies");

        let orphan = signed_delivery(&key, &here, "m-orphan", cancel_ack("d-missing"));
        let failed = deliver(orphan).await.expect("host");
        assert_eq!(failed, Err(issue(IssueCode::NotFound)));
        let key_id = peer_message_key(PEER_ENV, "m-orphan");
        let written = daemon
            .host(move |tx| Ok(tx.get::<v1::HostReceipt>(&key_id).is_some()))
            .await
            .expect("host")
            .expect("read");
        assert!(!written, "a failed apply rolls the receipt back");
        daemon.shutdown();
    }

    /// A pre-seam delivery row, exactly as HEAD^ wrote it: colon key, Completed, no digest.
    #[tokio::test]
    async fn a_pre_seam_colon_keyed_delivery_is_a_conflict_never_a_replay() {
        let dir = TempDir(
            std::env::temp_dir().join(format!("akort-remote-preseam-{}", std::process::id())),
        );
        let daemon = crate::AkortDaemon::open(crate::DaemonConfig::new(&dir.0)).expect("open");
        let key = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        let here = daemon.environment_id().to_owned();
        let message_id = "m-legacy";
        let request = signed_delivery(
            &key,
            &here,
            message_id,
            prost::Message::encode_to_vec(&v1::PeerPayload::default()),
        );
        let pin = peer_pin(&key);
        let hashed = peer_message_key(PEER_ENV, message_id);
        let (outcome, legacy_after, hashed_written) = daemon
            .host(move |tx| {
                crate::mesh::pin_peer(tx, &pin, 0)?;
                let id = format!("{PEER_ENV}:{message_id}");
                let legacy = v1::HostReceipt {
                    r#ref: Some(tx.make_ref("host_receipts", &id, 1)),
                    origin_environment_id: PEER_ENV.into(),
                    message_id: message_id.into(),
                    receipt: Some(v1::Receipt {
                        client_request_id: message_id.into(),
                        phase: Some(v1::ReceiptPhase::Completed as i32),
                        revision: 1,
                        result: request.payload_ref.clone(),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                tx.put(legacy.clone());
                tx.actor = PEER;
                tx.device = PEER;
                let outcome = deliver_peer_message(tx, &request).map(|_| ());
                Ok((
                    outcome,
                    tx.get::<v1::HostReceipt>(&id).cloned() == Some(legacy),
                    tx.get::<v1::HostReceipt>(&hashed).is_some(),
                ))
            })
            .await
            .expect("host")
            .expect("tx");
        assert_eq!(outcome, Err(issue(IssueCode::IdempotencyConflict)));
        assert!(legacy_after, "the legacy row is left untouched");
        assert!(!hashed_written, "no new receipt, so nothing is re-applied");
        daemon.shutdown();
    }

    /// Dismissal proof for the legacy-transfer collision: a legacy `transfer:` HostReceipt has an
    /// empty digest and a `:`-delimited id, while peer keys are hex; even a planted empty-digest row
    /// at the peer key is a conflict, never a replay.
    #[tokio::test]
    async fn peer_delivery_never_replays_a_legacy_transfer_receipt() {
        let dir = TempDir(
            std::env::temp_dir().join(format!("akort-remote-legacy-{}", std::process::id())),
        );
        let daemon = crate::AkortDaemon::open(crate::DaemonConfig::new(&dir.0)).expect("open");
        let key = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        let here = daemon.environment_id().to_owned();
        let message_id = "transfer:h1";
        let legacy_id = format!("{PEER_ENV}:transfer:h1");
        let peer_key = peer_message_key(PEER_ENV, message_id);
        assert_ne!(peer_key, legacy_id);
        assert!(
            peer_key.bytes().all(|b| b.is_ascii_hexdigit()),
            "peer keys are hex, so no `:`-delimited legacy id can equal one"
        );

        let payload = prost::Message::encode_to_vec(&v1::PeerPayload::default());
        let sent_at_ms = 1_700_000_000_000;
        let signature = akort_mesh::canon::sign(
            &key,
            &akort_mesh::canon::peer_envelope(&akort_mesh::canon::PeerEnvelopeFields {
                origin_env_id: PEER_ENV,
                destination_env_id: &here,
                message_id,
                sent_at_ms,
                payload: &payload,
            }),
        );
        let request = v1::DeliverPeerMessageRequest {
            origin_id: PEER_ENV.into(),
            message_id: message_id.into(),
            payload_ref: Some(v1::Ref {
                kind: "peer_payloads".into(),
                id: message_id.into(),
                ..Default::default()
            }),
            envelope: Some(v1::PeerEnvelope {
                origin_env_id: PEER_ENV.into(),
                destination_env_id: here,
                message_id: message_id.into(),
                sent_at: akort_mesh::canon::timestamp_from_ms(sent_at_ms).ok(),
                payload,
                origin_ed25519_sig: signature.to_vec(),
            }),
            ..Default::default()
        };
        let pin = crate::mesh::PeerPin {
            env_id: PEER_ENV.into(),
            ed25519_pub: key.verifying_key().to_bytes(),
            noise_x25519_pub: [5; 32],
            sealing_x25519_pub: [6; 32],
            revoked: false,
        };
        let outcome = daemon
            .host(move |tx| {
                crate::mesh::pin_peer(tx, &pin, 0)?;
                legacy_transfer_receipt(tx, &legacy_id, message_id);
                tx.actor = PEER;
                tx.device = PEER;
                let beside_legacy = deliver_peer_message(tx, &request).map(|_| ());
                let no_new_row = tx.get::<v1::HostReceipt>(&peer_key).is_none();
                legacy_transfer_receipt(tx, &peer_key, message_id);
                let on_planted = deliver_peer_message(tx, &request).map(|_| ());
                Ok((beside_legacy, on_planted, no_new_row))
            })
            .await
            .expect("host")
            .expect("tx");
        assert_eq!(
            outcome.0,
            Err(issue(IssueCode::IdempotencyConflict)),
            "a legacy colon-keyed row is a conflict, never a replay"
        );
        assert_eq!(
            outcome.1,
            Err(issue(IssueCode::IdempotencyConflict)),
            "an empty-digest row at the peer key is a conflict, not a replay"
        );
        assert!(
            outcome.2,
            "the conflicting legacy retry wrote no new receipt"
        );
        daemon.shutdown();
    }
    /// A signed payload that is not a `PeerPayload` is refused before the inbox write, so no row is stuck Accepted.
    #[tokio::test]
    async fn a_signed_undecodable_payload_is_refused_without_an_inbox_row() {
        let dir = TempDir(
            std::env::temp_dir().join(format!("akort-remote-garbage-{}", std::process::id())),
        );
        let daemon = crate::AkortDaemon::open(crate::DaemonConfig::new(&dir.0)).expect("open");
        let key = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        let here = daemon.environment_id().to_owned();
        let message_id = "m-garbage";
        let payload = b"peer-payload".to_vec();
        assert!(<v1::PeerPayload as prost::Message>::decode(payload.as_slice()).is_err());
        let sent_at_ms = 1_700_000_000_000;
        let signature = akort_mesh::canon::sign(
            &key,
            &akort_mesh::canon::peer_envelope(&akort_mesh::canon::PeerEnvelopeFields {
                origin_env_id: PEER_ENV,
                destination_env_id: &here,
                message_id,
                sent_at_ms,
                payload: &payload,
            }),
        );
        let request = v1::DeliverPeerMessageRequest {
            origin_id: PEER_ENV.into(),
            message_id: message_id.into(),
            payload_ref: Some(v1::Ref {
                kind: "peer_payloads".into(),
                id: message_id.into(),
                ..Default::default()
            }),
            envelope: Some(v1::PeerEnvelope {
                origin_env_id: PEER_ENV.into(),
                destination_env_id: here,
                message_id: message_id.into(),
                sent_at: akort_mesh::canon::timestamp_from_ms(sent_at_ms).ok(),
                payload,
                origin_ed25519_sig: signature.to_vec(),
            }),
            ..Default::default()
        };
        let pin = crate::mesh::PeerPin {
            env_id: PEER_ENV.into(),
            ed25519_pub: key.verifying_key().to_bytes(),
            noise_x25519_pub: [5; 32],
            sealing_x25519_pub: [6; 32],
            revoked: false,
        };
        let key_id = peer_message_key(PEER_ENV, message_id);
        let (outcome, row) = daemon
            .host(move |tx| {
                crate::mesh::pin_peer(tx, &pin, 0)?;
                tx.actor = PEER;
                tx.device = PEER;
                let outcome = deliver_peer_message(tx, &request).map(|_| ());
                Ok((outcome, tx.get::<v1::HostReceipt>(&key_id).is_some()))
            })
            .await
            .expect("host")
            .expect("tx");
        assert_eq!(outcome, Err(invalid()));
        assert!(!row, "no inbox row for an undecodable payload");
        daemon.shutdown();
    }
}
