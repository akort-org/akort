use akort_proto::v1;
use tonic::Status;

use super::{Actor, AkortDaemon, PeerTransport};
use crate::authz::{self, ActorKind};
use crate::error::DaemonError;

/// Plaintext gRPC is served only on loopback unless the dev override explicitly allows a remote bind.
pub fn validate_plaintext_listener(
    addr: std::net::SocketAddr,
    allow_plaintext: bool,
) -> Result<(), DaemonError> {
    if addr.ip().to_canonical().is_loopback() || allow_plaintext {
        return Ok(());
    }
    Err(DaemonError::InsecureListener(addr))
}

pub fn credential_digest(device_id: &str, credential: &str) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"akort-auth-v1:");
    hasher.update(device_id.as_bytes());
    hasher.update(b":");
    hasher.update(credential.as_bytes());
    hex::encode(hasher.finalize())
}

fn credential_matches(stored_digest: &str, device_id: &str, presented: &str) -> bool {
    let presented = credential_digest(device_id, presented);
    authz::constant_time_str_eq(stored_digest, &presented)
}

impl AkortDaemon {
    pub fn check_plaintext_listener(&self, addr: std::net::SocketAddr) -> Result<(), DaemonError> {
        #[cfg(any(test, feature = "dev-insecure-plaintext"))]
        let allow = self.allow_insecure_plaintext_remote;
        #[cfg(not(any(test, feature = "dev-insecure-plaintext")))]
        let allow = false;
        validate_plaintext_listener(addr, allow)
    }

    pub fn is_device_revoked(&self, device_id: &str) -> bool {
        self.read(|state| {
            state
                .get::<v1::Device>(device_id)
                .is_some_and(|device| device.revoked)
        })
    }

    pub fn authenticate(
        &self,
        actor_header: Option<&str>,
        device_header: Option<&str>,
        credential_header: Option<&str>,
        is_loopback: bool,
    ) -> Result<Actor, Status> {
        let actor_header = actor_header.filter(|v| !v.is_empty());
        let device_header = device_header.filter(|v| !v.is_empty());
        let presented = credential_header
            .filter(|v| !v.is_empty())
            .ok_or_else(|| Status::unauthenticated("credentials required"))?;
        if presented.starts_with(authz::AGENT_TOKEN_PREFIX) {
            return Err(Status::unauthenticated(
                "agent bearer tokens require authenticate_request",
            ));
        }
        if presented.starts_with(authz::BRIDGE_TOKEN_PREFIX) {
            return Err(Status::unauthenticated(
                "bridge bearer tokens require authenticate_request",
            ));
        }
        let local_device = self.trusted_local_device.as_deref();
        if is_loopback && authz::constant_time_str_eq(presented, self.owner_session_token.as_str())
        {
            let device_id = match (device_header, local_device) {
                (Some(claimed), Some(configured)) if claimed == configured => configured,
                (None, Some(configured)) => configured,
                (Some(_), Some(_)) => {
                    return Err(Status::unauthenticated(
                        "device header does not match local owner device",
                    ));
                }
                (_, None) => {
                    return Err(Status::unauthenticated("local owner device disabled"));
                }
            };
            if self.is_device_revoked(device_id) {
                return Err(Status::permission_denied("device revoked"));
            }
            if actor_header.is_some_and(|claimed| claimed != "owner") {
                return Err(Status::unauthenticated(
                    "actor does not match local owner principal",
                ));
            }
            return Ok(Actor::owner_with("owner", device_id));
        }
        let device_id =
            device_header.ok_or_else(|| Status::unauthenticated("device credentials required"))?;
        let (device, stored, requires_repair) = self.read(|s| {
            (
                s.get::<v1::Device>(device_id).cloned(),
                s.internal.device_credentials.get(device_id).cloned(),
                s.internal.devices_requiring_repair.contains(device_id),
            )
        });
        let Some(device) = device else {
            return Err(Status::unauthenticated("unknown device"));
        };
        let Some(stored) = stored else {
            if requires_repair {
                return Err(Status::unauthenticated(
                    "device credential requires re-pairing",
                ));
            }
            return Err(Status::unauthenticated("unknown device"));
        };
        if !credential_matches(&stored, device_id, presented) {
            return Err(Status::unauthenticated("device credential rejected"));
        }
        if device.revoked {
            return Err(Status::permission_denied("device revoked"));
        }
        let principal = if device.principal_id.is_empty() {
            "owner".to_owned()
        } else {
            device.principal_id.clone()
        };
        if actor_header.is_some_and(|claimed| claimed != principal) {
            return Err(Status::unauthenticated(
                "actor does not match registered device principal",
            ));
        }
        Ok(Actor::device(principal, device_id))
    }

    pub async fn authenticate_request(
        &self,
        actor_header: Option<&str>,
        device_header: Option<&str>,
        credential_header: Option<&str>,
        peer: PeerTransport,
    ) -> Result<Actor, Status> {
        let actor_header = actor_header.filter(|v| !v.is_empty());
        let device_header = device_header.filter(|v| !v.is_empty());
        let presented = credential_header
            .filter(|v| !v.is_empty())
            .ok_or_else(|| Status::unauthenticated("credentials required"))?;
        if presented.starts_with(authz::AGENT_TOKEN_PREFIX) {
            if !peer.is_local() {
                return Err(Status::unauthenticated(
                    "agent bearer tokens are accepted only on local transport",
                ));
            }
            return self
                .authenticate_agent_token(actor_header, device_header, presented)
                .await;
        }
        if presented.starts_with(authz::BRIDGE_TOKEN_PREFIX) {
            // Loopback TCP is local but not owner-private; only the 0600 UDS / SID-scoped pipe carries bridge bearers.
            if peer != PeerTransport::UnixSocket {
                return Err(Status::permission_denied(
                    "bridge credentials require local IPC",
                ));
            }
            return self
                .authenticate_bridge_token(actor_header, device_header, presented)
                .await;
        }
        self.authenticate(
            actor_header,
            device_header,
            Some(presented),
            peer.is_local(),
        )
    }

    async fn authenticate_agent_token(
        &self,
        actor_header: Option<&str>,
        device_header: Option<&str>,
        bearer_token: &str,
    ) -> Result<Actor, Status> {
        let (token_id, _mac_hex) = authz::parse_agent_bearer(bearer_token)
            .ok_or_else(|| Status::unauthenticated("malformed agent bearer token"))?;
        let token_id = token_id.to_owned();
        let query_token_id = token_id.clone();
        let presented_digest = authz::token_digest_hex(bearer_token);
        type TokenRow = (String, String, String, i64, i64, String, i64);
        let row: Option<(TokenRow, Option<authz::CanonicalRole>)> = self
            .store
            .read_sql(move |conn| {
                use rusqlite::{OptionalExtension, params};
                let row: Option<TokenRow> = conn.query_row(
                    "SELECT agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked
                     FROM agent_tokens
                     WHERE token_id = ?1",
                    params![query_token_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(DaemonError::from)?;
                Ok(row.map(|row| {
                    let role = authz::effective_role_class(conn, &row.1);
                    (row, role)
                }))
            })
            .await?;
        let Some((
            (agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked),
            role,
        )) = row
        else {
            return Err(Status::unauthenticated("unknown agent token"));
        };
        if !authz::constant_time_str_eq(&secret_digest, &presented_digest) {
            return Err(Status::unauthenticated("agent token rejected"));
        }
        if revoked != 0 {
            return Err(Status::permission_denied("agent token revoked"));
        }
        if owner_epoch < 0 || pin_generation < 0 {
            return Err(Status::permission_denied("invalid agent token fences"));
        }
        let owner_epoch = owner_epoch as u64;
        let pin_generation = pin_generation as u64;
        let expected_device = authz::agent_device_id(&agent_id);
        if actor_header.is_some_and(|claimed| claimed != agent_id) {
            return Err(Status::unauthenticated(
                "actor header does not match agent token",
            ));
        }
        if device_header.is_some_and(|claimed| claimed != expected_device) {
            return Err(Status::unauthenticated(
                "device header does not match agent token",
            ));
        }
        self.read(|state| {
            authz::verify_agent_state_fences(
                state,
                &agent_id,
                &role_key,
                role,
                &mission_id,
                owner_epoch,
                pin_generation,
            )
        })?;
        Ok(Actor::agent(
            token_id,
            agent_id,
            role_key,
            mission_id,
            owner_epoch,
            pin_generation,
        ))
    }

    async fn authenticate_bridge_token(
        &self,
        actor_header: Option<&str>,
        device_header: Option<&str>,
        bearer_token: &str,
    ) -> Result<Actor, Status> {
        let (token_id, _secret) = authz::parse_bridge_bearer(bearer_token)
            .ok_or_else(|| Status::unauthenticated("malformed bridge bearer token"))?;
        let record = self.live_bridge_token(token_id.to_owned()).await?;
        if !authz::constant_time_str_eq(&authz::token_digest_hex(bearer_token), &record.digest_hex)
        {
            return Err(Status::unauthenticated("bridge token rejected"));
        }
        authz::check_bridge_token_live(&record, self.now().timestamp_millis())?;
        let expected = authz::bridge_device_id(&record.token_id);
        if actor_header.is_some_and(|claimed| claimed != expected) {
            return Err(Status::unauthenticated(
                "actor header does not match bridge token",
            ));
        }
        if device_header.is_some_and(|claimed| claimed != expected) {
            return Err(Status::unauthenticated(
                "device header does not match bridge token",
            ));
        }
        Ok(Actor::bridge(record.token_id, record.profile_id))
    }

    pub(super) async fn live_bridge_token(
        &self,
        token_id: String,
    ) -> Result<crate::ipc::BridgeTokenRecord, Status> {
        self.store
            .read_sql(move |conn| crate::ipc::lookup_bridge_token(conn, &token_id))
            .await?
            .ok_or_else(|| Status::unauthenticated("unknown bridge token"))
    }

    pub(super) async fn verify_actor_active(&self, actor: &Actor) -> Result<(), Status> {
        if self.is_device_revoked(&actor.device) {
            return Err(Status::permission_denied("device revoked"));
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
            let tid = token_id.clone();
            let aid = agent_id.clone();
            let rk = role_key.clone();
            let mid = mission_id.clone();
            let oe = *owner_epoch;
            let pg = *pin_generation;
            let (active, role) = self
                .store
                .read_sql(move |conn| {
                    let active = authz::check_agent_token_unrevoked_sql(
                        conn, &tid, &aid, &rk, &mid, oe, pg,
                    )?;
                    Ok((active, authz::effective_role_class(conn, &rk)))
                })
                .await?;
            if !active {
                return Err(Status::permission_denied("agent token revoked or inactive"));
            }
            self.read(|state| {
                authz::verify_agent_state_fences(
                    state,
                    agent_id,
                    role_key,
                    role,
                    mission_id,
                    *owner_epoch,
                    *pin_generation,
                )
            })?;
        }
        if let ActorKind::Bridge { token_id, .. } = &actor.kind {
            let record = self.live_bridge_token(token_id.clone()).await?;
            authz::check_bridge_token_live(&record, self.now().timestamp_millis())?;
        }
        Ok(())
    }
}
