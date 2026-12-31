use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;
use rusqlite::{OptionalExtension, params};
use tonic::Status;

use super::bearer::check_bridge_token_live;
use super::roles::{CanonicalRole, effective_role_class};
use super::scope::canonical_agent_mission;
use crate::error::DaemonError;
use crate::identity::ActorKind;
use crate::state::DaemonState;

/// `role` is `effective_role_class(role_key)`, resolved by the caller where the ledger is readable.
pub fn verify_agent_state_fences(
    state: &DaemonState,
    agent_id: &str,
    role_key: &str,
    role: Option<CanonicalRole>,
    mission_id: &str,
    owner_epoch: u64,
    pin_generation: u64,
) -> Result<CanonicalRole, Status> {
    let role =
        role.ok_or_else(|| Status::permission_denied(format!("unknown agent role {role_key:?}")))?;
    let agent = state
        .get::<v1::Agent>(agent_id)
        .ok_or_else(|| Status::permission_denied("agent not found in canonical registry"))?;
    let row_matches = match CanonicalRole::parse(role_key) {
        Some(_) => CanonicalRole::parse(&agent.role_key) == Some(role),
        None => agent.role_key == role_key,
    };
    if !row_matches {
        return Err(Status::permission_denied(
            "agent token role does not match canonical agent role",
        ));
    }
    if canonical_agent_mission(state, agent_id) != Some(mission_id) {
        return Err(Status::permission_denied(
            "agent token mission does not match canonical mission",
        ));
    }
    let Some(mission) = state.internal.missions.get(mission_id) else {
        return Err(Status::permission_denied(
            "mission not found in canonical registry",
        ));
    };
    if mission.owner_epoch != owner_epoch {
        return Err(Status::permission_denied(
            "agent token owner_epoch is stale",
        ));
    }
    let current_pin_gen = state
        .get::<v1::Pin>(agent_id)
        .map(|pin| pin.generation)
        .ok_or_else(|| Status::permission_denied("agent has no live pin"))?;
    if current_pin_gen != pin_generation {
        return Err(Status::permission_denied(
            "agent token pin_generation is stale",
        ));
    }
    Ok(role)
}

pub fn check_agent_token_unrevoked_sql(
    conn: &rusqlite::Connection,
    token_id: &str,
    agent_id: &str,
    role_key: &str,
    mission_id: &str,
    owner_epoch: u64,
    pin_generation: u64,
) -> Result<bool, DaemonError> {
    if token_id.is_empty() {
        return Ok(false);
    }
    let revoked: Option<i64> = conn
        .query_row(
            "SELECT revoked FROM agent_tokens
             WHERE token_id = ?1
               AND agent_id = ?2
               AND role_key = ?3
               AND mission_id = ?4
               AND owner_epoch = ?5
               AND pin_generation = ?6",
            params![
                token_id,
                agent_id,
                role_key,
                mission_id,
                owner_epoch as i64,
                pin_generation as i64
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(revoked == Some(0))
}

pub fn verify_actor_active_in_tx(
    conn: &rusqlite::Connection,
    state: &DaemonState,
    actor: &Actor,
) -> Result<(), Status> {
    verify_actor_active_in_tx_at(conn, state, actor, chrono::Utc::now().timestamp_millis())
}

/// `now_ms` must come from the daemon clock so bridge expiry agrees with bearer authentication.
pub fn verify_actor_active_in_tx_at(
    conn: &rusqlite::Connection,
    state: &DaemonState,
    actor: &Actor,
    now_ms: i64,
) -> Result<(), Status> {
    verify_actor_active_at(conn, state, actor, now_ms, UnknownBridge::Denied)
}

/// How a bridge whose token record is gone is refused.
#[derive(Debug, Clone, Copy)]
#[doc(hidden)]
pub enum UnknownBridge {
    Denied,
    Unauthenticated,
}

#[doc(hidden)]
pub fn verify_actor_active_at(
    conn: &rusqlite::Connection,
    state: &DaemonState,
    actor: &Actor,
    now_ms: i64,
    unknown_bridge: UnknownBridge,
) -> Result<(), Status> {
    if state
        .get::<v1::Device>(&actor.device)
        .is_some_and(|device| device.revoked)
    {
        return Err(Status::permission_denied("device revoked"));
    }
    if let ActorKind::Bridge { token_id, .. } = &actor.kind {
        let record =
            crate::ipc::lookup_bridge_token(conn, token_id)?.ok_or_else(
                || match unknown_bridge {
                    UnknownBridge::Denied => {
                        Status::permission_denied("bridge token revoked or unknown")
                    }
                    UnknownBridge::Unauthenticated => {
                        Status::unauthenticated("unknown bridge token")
                    }
                },
            )?;
        check_bridge_token_live(&record, now_ms)?;
    }
    if let ActorKind::Agent {
        token_id,
        agent_id,
        role_key,
        mission_id,
        owner_epoch,
        pin_generation,
    } = &actor.kind
    {
        let active = check_agent_token_unrevoked_sql(
            conn,
            token_id,
            agent_id,
            role_key,
            mission_id,
            *owner_epoch,
            *pin_generation,
        )?;
        if !active {
            return Err(Status::permission_denied("agent token revoked or inactive"));
        }
        verify_agent_state_fences(
            state,
            agent_id,
            role_key,
            effective_role_class(conn, role_key),
            mission_id,
            *owner_epoch,
            *pin_generation,
        )?;
    }
    Ok(())
}
