//! T8 · S5 signed command forwarding; gateway-ingress and destination checks stay separate.
//!
//! The gateway only filters: it never decodes the payload and grants no authority. The
//! destination re-proves everything from its own pins and `device_keys` inside the writer,
//! before receipt replay, then runs the command as the signing device.

use std::sync::Arc;

use akort_mesh::canon;
use rusqlite::{Connection, OptionalExtension, params};
use tonic::Status;

use super::policy::{self, Proof, Rpc, Verdict};
use super::{ConnCtx, DispatchState, MeshPeer, MeshRuntime, Scope, ScopeSet};
use crate::DaemonCore;
use crate::identity::Actor;
use crate::state::DaemonState;
use crate::v1;

pub const MAX_PAYLOAD_BYTES: usize = 1 << 20;
pub const MAX_TTL_MS: u64 = 5 * 60 * 1000;

fn denied(reason: impl Into<String>) -> Status {
    Status::permission_denied(reason.into())
}

fn expires_at_ms(envelope: &v1::ForwardedCommandEnvelope) -> Result<u64, Status> {
    let expires_at = envelope
        .expires_at
        .as_ref()
        .ok_or_else(|| denied("forwarded command has no expiry"))?;
    canon::timestamp_ms(expires_at)
        .map_err(|err| denied(format!("forwarded command expiry: {err}")))
}

pub fn now_ms(runtime: &MeshRuntime) -> u64 {
    u64::try_from(runtime.clock().now_ms()).unwrap_or(0)
}

/// The `akort-fwd-cmd-v1` message; the digest field must match the payload it travels with.
fn signed_message(
    envelope: &v1::ForwardedCommandEnvelope,
) -> Result<canon::CanonicalMessage, Status> {
    if envelope.canonical_command_sha256 != canon::sha256(&envelope.command_payload) {
        return Err(denied(
            "forwarded command digest does not match its payload",
        ));
    }
    Ok(canon::forwarded_command(&canon::ForwardedCommandFields {
        device_id: &envelope.device_id,
        principal_id: &envelope.principal_id,
        target_env_id: &envelope.target_env_id,
        method: &envelope.method,
        payload: &envelope.command_payload,
        client_request_id: &envelope.client_request_id,
        owner_epoch: envelope.owner_epoch,
        dispatch_fence: envelope.dispatch_fence,
        operation_scope: &envelope.operation_scope,
        expires_at_ms: expires_at_ms(envelope)?,
    }))
}

fn verify_signature(
    envelope: &v1::ForwardedCommandEnvelope,
    ed25519_pub: &[u8],
) -> Result<(), Status> {
    canon::verify(
        ed25519_pub,
        &signed_message(envelope)?,
        &envelope.device_ed25519_sig,
    )
    .map_err(|_| denied("forwarded command signature does not verify"))
}

/// The one scope a forwarded command may claim (by `Command::METHOD`); `operation_scope` must name it.
pub fn required_scope(command_method: &str) -> Scope {
    match Rpc::command(command_method) {
        Rpc::AnswerRequest => Scope::Answer,
        _ => Scope::Write,
    }
}

/// S5 gateway ingress, before relaying byte-for-byte. A filter only: it never decodes the payload.
pub fn check_gateway_ingress(
    runtime: &MeshRuntime,
    actor: &Actor,
    ctx: &ConnCtx,
    self_env_id: &str,
    target_pinned: bool,
    envelope: &v1::ForwardedCommandEnvelope,
) -> Result<(), Status> {
    let caller_grant = runtime.device_grant(&actor.device);
    match policy::check(
        Rpc::ForwardSignedCommand,
        actor,
        ctx,
        caller_grant.as_deref(),
    ) {
        Verdict::Allow => {}
        Verdict::AllowWithProof(Proof::GatewayIngress) => {
            if envelope.device_id != actor.device || envelope.principal_id != actor.principal {
                return Err(denied(
                    "forwarded command names a different device or principal",
                ));
            }
        }
        _ => return Err(denied("caller lacks the gateway forward scope")),
    }
    if envelope.target_env_id.is_empty() || envelope.target_env_id == self_env_id {
        return Err(denied("forward target must be a linked peer"));
    }
    if !target_pinned {
        return Err(denied("forward target is not a live pinned peer"));
    }
    let now = now_ms(runtime);
    let expires_at = expires_at_ms(envelope)?;
    if expires_at <= now || expires_at > now.saturating_add(MAX_TTL_MS) {
        return Err(denied(
            "forwarded command expiry is outside (now, now+5min]",
        ));
    }
    if envelope.command_payload.len() > MAX_PAYLOAD_BYTES {
        return Err(Status::invalid_argument(
            "forwarded command payload exceeds 1 MiB",
        ));
    }
    let device = runtime
        .device_grant(&envelope.device_id)
        .filter(|grant| !grant.revoked && grant.principal_id == envelope.principal_id)
        .ok_or_else(|| denied("forwarding device is not paired with this gateway"))?;
    verify_signature(envelope, &device.ed25519_pub)
}

fn sql_denied(_: rusqlite::Error) -> Status {
    Status::internal("forward admission query failed")
}

/// S5 destination checks, inside the writer before replay; every fact comes from this host's rows.
pub fn check_destination(
    sql: &Connection,
    state: &DaemonState,
    self_env_id: &str,
    now_ms: u64,
    relay: &MeshPeer,
    scope: Scope,
    envelope: &v1::ForwardedCommandEnvelope,
) -> Result<(), Status> {
    let pinned: bool = sql
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM mesh_peer_pins
             WHERE env_id = ?1 AND noise_x25519_pub = ?2 AND revoked = 0)",
            params![relay.env_id, relay.noise_static],
            |row| row.get(0),
        )
        .map_err(sql_denied)?;
    if !pinned {
        return Err(denied("relaying gateway is not a live pinned peer"));
    }
    let device: Option<(String, Vec<u8>, String, bool)> = sql
        .query_row(
            "SELECT principal_id, ed25519_pub, scopes_json, revoked FROM device_keys WHERE device_id = ?1",
            params![envelope.device_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(sql_denied)?;
    let Some((principal_id, ed25519_pub, scopes_json, revoked)) = device else {
        return Err(denied("device holds no cert issued by this environment"));
    };
    if revoked {
        return Err(denied("device grant revoked"));
    }
    if principal_id != envelope.principal_id {
        return Err(denied("forwarded principal does not match the device cert"));
    }
    let scopes =
        ScopeSet::from_json(&scopes_json).map_err(|_| denied("device scopes unreadable"))?;
    if envelope.operation_scope != scope.as_str() || !scopes.contains(scope) {
        return Err(denied("forwarded command is outside the device cert scope"));
    }
    verify_signature(envelope, &ed25519_pub)?;
    if envelope.target_env_id != self_env_id {
        return Err(denied("forwarded command targets another environment"));
    }
    canon::check_unexpired(now_ms, expires_at_ms(envelope)?)
        .map_err(|_| denied("forwarded command expired"))?;
    check_fences(sql, state, envelope)
}

/// The signed `owner_epoch` is the meta target's (bound in `decode`); here it must be current.
/// A command on a lane with a non-terminal dispatch carries that dispatch's fence; any other carries 0.
fn check_fences(
    sql: &Connection,
    state: &DaemonState,
    envelope: &v1::ForwardedCommandEnvelope,
) -> Result<(), Status> {
    let target = envelope.meta.as_ref().and_then(|meta| meta.target.as_ref());
    let lane_id = target.and_then(|t| non_empty(t.node_id.as_ref()));
    let mission_id = target
        .and_then(|t| non_empty(t.mission_id.as_ref()))
        .map(str::to_owned)
        .or_else(|| {
            lane_id.and_then(|lane| state.internal.nodes.get(lane).map(|n| n.mission_id.clone()))
        });
    if let Some(mission) = mission_id
        .as_deref()
        .and_then(|id| state.internal.missions.get(id))
        && mission.owner_epoch != envelope.owner_epoch
    {
        return Err(denied("forwarded command owner_epoch is stale"));
    }
    let active = match lane_id {
        Some(lane) => match mission_id.as_deref() {
            Some(mission) => active_dispatch(sql, mission, lane)?,
            None => None,
        },
        None => None,
    };
    match active {
        Some((fence, epoch))
            if fence == envelope.dispatch_fence && epoch == envelope.owner_epoch =>
        {
            Ok(())
        }
        None if envelope.dispatch_fence == 0 => Ok(()),
        _ => Err(denied("forwarded command dispatch_fence is not current")),
    }
}

fn non_empty(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|v| !v.is_empty())
}

/// `(dispatch_fence, owner_epoch)` of the lane's one non-terminal dispatch; two at once is refused.
fn active_dispatch(
    sql: &Connection,
    mission_id: &str,
    lane_id: &str,
) -> Result<Option<(u64, u64)>, Status> {
    let states = DispatchState::ACTIVE
        .iter()
        .map(|state| format!("'{}'", state.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let query = format!(
        "SELECT dispatch_fence, owner_epoch FROM remote_dispatches
         WHERE mission_id = ?1 AND lane_id = ?2 AND state IN ({states}) LIMIT 2"
    );
    let mut stmt = sql.prepare_cached(&query).map_err(sql_denied)?;
    let rows = stmt
        .query_map(params![mission_id, lane_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(sql_denied)?;
    match rows.as_slice() {
        [] => Ok(None),
        [(fence, epoch)] => Ok(Some((*fence as u64, *epoch as u64))),
        _ => Err(denied("lane has more than one active dispatch")),
    }
}

async fn target_pinned(daemon: &Arc<DaemonCore>, env_id: &str) -> Result<bool, Status> {
    let env_id = env_id.to_owned();
    daemon
        .query_ledger(move |sql| {
            Ok(sql.query_row(
                "SELECT EXISTS (SELECT 1 FROM mesh_peer_pins WHERE env_id = ?1 AND revoked = 0)",
                params![env_id],
                |row| row.get(0),
            )?)
        })
        .await
}

/// Gateway ingress for a client hop; `actor` must be the authenticated caller on `ctx`. `Ok` means the envelope may be relayed unchanged.
pub async fn gateway_ingress_check(
    daemon: &Arc<DaemonCore>,
    actor: &Actor,
    ctx: &ConnCtx,
    envelope: &v1::ForwardedCommandEnvelope,
) -> Result<(), Status> {
    let pinned = target_pinned(daemon, &envelope.target_env_id).await?;
    check_gateway_ingress(
        daemon.mesh(),
        actor,
        ctx,
        daemon.environment_id(),
        pinned,
        envelope,
    )
}

/// Relays an ingress-checked envelope unchanged to `target_env_id`; `peer_router` replaces this body.
pub async fn relay_to_destination(
    daemon: &Arc<DaemonCore>,
    envelope: v1::ForwardedCommandEnvelope,
) -> Result<v1::Receipt, Status> {
    super::peer_router::relay_forward(daemon, envelope).await
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
