use std::fmt;

use akort_proto::v1;
use hmac::{Hmac, KeyInit, Mac};
use rand::TryRngCore;
use rusqlite::params;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::authz::{self, ActorKind};
use crate::daemon::{Actor, AkortDaemon, PeerTransport};
use crate::error::Rejection;
use crate::mcp::McpError;
use crate::storage::Tx;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintTokenSpec {
    pub agent_id: String,
    pub role_key: String,
    pub mission_id: String,
    pub owner_epoch: u64,
    pub pin_generation: u64,
}

#[derive(Clone, PartialEq, Eq)]
pub struct MintedAgentToken {
    pub token_id: String,
    pub bearer: Zeroizing<String>,
    pub agent_id: String,
    pub role_key: String,
    pub mission_id: String,
    pub owner_epoch: u64,
    pub pin_generation: u64,
}

impl MintedAgentToken {
    pub fn bearer(&self) -> &str {
        self.bearer.as_str()
    }
}

impl fmt::Debug for MintedAgentToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MintedAgentToken")
            .field("token_id", &self.token_id)
            .field("bearer", &"[redacted]")
            .field("agent_id", &self.agent_id)
            .field("role_key", &self.role_key)
            .field("mission_id", &self.mission_id)
            .field("owner_epoch", &self.owner_epoch)
            .field("pin_generation", &self.pin_generation)
            .finish()
    }
}

#[derive(Clone)]
pub struct McpTokenAuthority {
    key: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for McpTokenAuthority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpTokenAuthority")
            .field("key", &"[redacted]")
            .finish()
    }
}

fn unsupported() -> McpError {
    McpError::from_issue(crate::error::issue(v1::IssueCode::Unsupported).issue())
}

fn validate_token_field(name: &str, value: &str) -> Result<(), McpError> {
    if value.is_empty() {
        return Err(McpError::InvalidArgument(format!("{name} is required")));
    }
    if value.contains(':') || value.contains('\0') {
        return Err(McpError::InvalidArgument(format!(
            "{name} cannot contain ':' or NUL"
        )));
    }
    Ok(())
}

impl McpTokenAuthority {
    pub fn new() -> Result<Self, McpError> {
        let mut key = Zeroizing::new([0u8; 32]);
        rand::rngs::OsRng
            .try_fill_bytes(key.as_mut())
            .map_err(|error| McpError::Internal(format!("os csprng failed: {error}")))?;
        Ok(Self { key })
    }

    pub fn from_key(key: [u8; 32]) -> Self {
        Self {
            key: Zeroizing::new(key),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_mac_bytes(
        &self,
        token_id: &str,
        env_id: &str,
        mission_id: &str,
        agent_id: &str,
        role_key: &str,
        owner_epoch: u64,
        pin_generation: u64,
    ) -> [u8; 32] {
        let payload = format!(
            "{token_id}:{env_id}:{mission_id}:{agent_id}:{role_key}:{owner_epoch}:{pin_generation}"
        );
        let mut mac = HmacSha256::new_from_slice(self.key.as_slice())
            .expect("hmac-sha256 accepts 32-byte keys");
        mac.update(payload.as_bytes());
        let output = mac.finalize().into_bytes();
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&output);
        bytes
    }

    pub async fn mint_agent_token(
        &self,
        daemon: &AkortDaemon,
        spec: MintTokenSpec,
    ) -> Result<MintedAgentToken, McpError> {
        let authority = self.clone();
        daemon
            .host(move |tx| Ok(authority.mint_in_tx(tx, &spec)))
            .await
            .map_err(McpError::from)?
            .map_err(|rej| McpError::from_issue(rej.issue()))?
    }

    /// Mints and stores a bearer inside the caller's write transaction; an `Err` has written nothing.
    pub fn mint_in_tx(
        &self,
        tx: &mut Tx,
        spec: &MintTokenSpec,
    ) -> Result<MintedAgentToken, McpError> {
        validate_token_field("agent_id", &spec.agent_id)?;
        validate_token_field("role_key", &spec.role_key)?;
        validate_token_field("mission_id", &spec.mission_id)?;
        if authz::effective_role_class(tx.sql, &spec.role_key).is_none() {
            return Err(McpError::InvalidArgument(format!(
                "unknown agent role {:?}",
                spec.role_key
            )));
        }
        if spec.owner_epoch < 1 || spec.owner_epoch > i64::MAX as u64 {
            return Err(McpError::InvalidArgument(
                "owner_epoch must be in 1..=i64::MAX".into(),
            ));
        }
        if spec.pin_generation > i64::MAX as u64 {
            return Err(McpError::InvalidArgument(
                "pin_generation must be <= i64::MAX".into(),
            ));
        }

        let token_id = uuid::Uuid::now_v7().to_string();
        let mac_bytes = self.compute_mac_bytes(
            &token_id,
            tx.env,
            &spec.mission_id,
            &spec.agent_id,
            &spec.role_key,
            spec.owner_epoch,
            spec.pin_generation,
        );
        let mac_hex = hex::encode(mac_bytes);
        let bearer = Zeroizing::new(format!("{}{token_id}:{mac_hex}", authz::AGENT_TOKEN_PREFIX));
        tx.sql
            .execute(
                "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                params![
                    token_id,
                    spec.agent_id,
                    spec.role_key,
                    spec.mission_id,
                    spec.owner_epoch as i64,
                    spec.pin_generation as i64,
                    authz::token_digest_hex(bearer.as_str()),
                ],
            )
            .map_err(|_| unsupported())?;
        record_issued_pin(tx, &spec.agent_id, spec.pin_generation)
            .map_err(|rejection| McpError::from_issue(rejection.issue()))?;

        Ok(MintedAgentToken {
            token_id,
            bearer,
            agent_id: spec.agent_id.clone(),
            role_key: spec.role_key.clone(),
            mission_id: spec.mission_id.clone(),
            owner_epoch: spec.owner_epoch,
            pin_generation: spec.pin_generation,
        })
    }

    /// `mint_in_tx` that also revokes every other live bearer of the agent: one process holds one bearer.
    pub fn mint_superseding_in_tx(
        &self,
        tx: &mut Tx,
        spec: &MintTokenSpec,
    ) -> Result<MintedAgentToken, McpError> {
        let minted = self.mint_in_tx(tx, spec)?;
        tx.sql
            .execute(
                "UPDATE agent_tokens SET revoked = 1 WHERE agent_id = ?1 AND revoked = 0 AND token_id != ?2",
                params![spec.agent_id, minted.token_id],
            )
            .map_err(|_| unsupported())?;
        Ok(minted)
    }

    pub async fn verify_agent_token(
        &self,
        daemon: &AkortDaemon,
        bearer: &str,
    ) -> Result<Actor, McpError> {
        let (parsed_token_id, presented_mac_hex) = authz::parse_agent_bearer(bearer)
            .ok_or_else(|| McpError::Unauthenticated("malformed agent bearer token".into()))?;
        let presented_mac = hex::decode(presented_mac_hex)
            .map_err(|_| McpError::Unauthenticated("malformed agent token MAC".into()))?;
        if presented_mac.len() != 32 || presented_mac_hex.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(McpError::Unauthenticated(
                "malformed agent token MAC".into(),
            ));
        }

        let actor = daemon
            .authenticate_request(None, None, Some(bearer), PeerTransport::UnixSocket)
            .await
            .map_err(McpError::from)?;

        let ActorKind::Agent {
            ref token_id,
            ref agent_id,
            ref role_key,
            ref mission_id,
            owner_epoch,
            pin_generation,
        } = actor.kind
        else {
            return Err(McpError::Unauthenticated(
                "bearer did not resolve to an agent actor".into(),
            ));
        };

        if token_id != parsed_token_id {
            return Err(McpError::Unauthenticated("agent token ID mismatch".into()));
        }

        let expected_mac = self.compute_mac_bytes(
            token_id,
            daemon.environment_id(),
            mission_id,
            agent_id,
            role_key,
            owner_epoch,
            pin_generation,
        );
        if !bool::from(expected_mac.as_slice().ct_eq(presented_mac.as_slice())) {
            return Err(McpError::Unauthenticated(
                "agent token HMAC signature verification failed".into(),
            ));
        }

        Ok(actor)
    }

    pub async fn revoke_agent_tokens(
        &self,
        daemon: &AkortDaemon,
        agent_id: &str,
    ) -> Result<u64, McpError> {
        revoke_agent_tokens(daemon, agent_id).await
    }

    pub async fn revoke_token(
        &self,
        daemon: &AkortDaemon,
        token_id: &str,
    ) -> Result<bool, McpError> {
        revoke_token(daemon, token_id).await
    }
}

pub async fn revoke_agent_tokens(daemon: &AkortDaemon, agent_id: &str) -> Result<u64, McpError> {
    if agent_id.is_empty() {
        return Err(McpError::InvalidArgument("agent_id is required".into()));
    }
    let agent_id = agent_id.to_owned();
    let updated = daemon
        .host(move |tx| revoke_agent_tokens_in_tx(tx, &agent_id))
        .await
        .map_err(McpError::from)?
        .map_err(|rej| McpError::from_issue(rej.issue()))?;
    Ok(updated)
}

/// Revokes every bearer minted for `agent_id` inside the caller's write transaction.
pub fn revoke_agent_tokens_in_tx(tx: &mut Tx, agent_id: &str) -> Result<u64, Rejection> {
    let changed = tx
        .sql
        .execute(
            "UPDATE agent_tokens SET revoked = 1 WHERE agent_id = ?1 AND revoked = 0",
            params![agent_id],
        )
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    Ok(changed as u64)
}

/// Revokes `token_id` inside the caller's write transaction; true when it was live.
pub fn revoke_token_in_tx(tx: &mut Tx, token_id: &str) -> Result<bool, Rejection> {
    let changed = tx
        .sql
        .execute(
            "UPDATE agent_tokens SET revoked = 1 WHERE token_id = ?1 AND revoked = 0",
            params![token_id],
        )
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    Ok(changed > 0)
}

/// Highest pin generation ever issued to `agent_id`: the live pin, any minted bearer, the persisted mark and, while the mark is
/// uninitialised, durable history (route events, handoff packets). The only reader every mark writer goes through.
pub fn pin_floor(tx: &Tx, agent_id: &str) -> Result<u64, Rejection> {
    let minted: i64 = tx
        .sql
        .query_row(
            "SELECT COALESCE(MAX(pin_generation), 0) FROM agent_tokens WHERE agent_id = ?1",
            params![agent_id],
            |row| row.get(0),
        )
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    let live = tx.get::<v1::Pin>(agent_id).map_or(0, |pin| pin.generation);
    let marked = tx
        .internal_ref()
        .agents
        .get(agent_id)
        .map_or(0, |meta| meta.pin_high_water);
    let minted =
        u64::try_from(minted).map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    let history = match marked {
        0 => issued_history_floor(tx, agent_id)?,
        _ => 0,
    };
    Ok(live.max(minted).max(marked).max(history))
}

/// The only writer of `pin_high_water`: records `generation` as issued on top of the full `pin_floor`, so initialising the
/// mark can never skip history. A missing agent record has no durable home for it.
fn record_issued_pin(tx: &mut Tx, agent_id: &str, generation: u64) -> Result<(), Rejection> {
    let mark = pin_floor(tx, agent_id)?.max(generation);
    if let Some(meta) = tx.internal().agents.get_mut(agent_id)
        && meta.pin_high_water < mark
    {
        meta.pin_high_water = mark;
    }
    Ok(())
}

/// The highest generation durable history shows issued to an agent that carries no mark yet: route events and handoff packets.
fn issued_history_floor(tx: &Tx, agent_id: &str) -> Result<u64, Rejection> {
    let routed = tx
        .rows::<v1::RouteEvent>()
        .values()
        .filter(|event| event.agent_id == agent_id)
        .map(|event| event.pin_generation)
        .max()
        .unwrap_or(0);
    let Some(thread_id) = tx
        .get::<v1::Agent>(agent_id)
        .map(|agent| agent.thread_id.as_str())
        .filter(|thread_id| !thread_id.is_empty())
    else {
        return Ok(routed);
    };
    let packeted: i64 = tx
        .sql
        .query_row(
            "SELECT COALESCE(MAX(to_generation), 0) FROM handoff_packets WHERE thread_id = ?1",
            params![thread_id],
            |row| row.get(0),
        )
        .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
    Ok(routed.max(u64::try_from(packeted).unwrap_or(0)))
}

/// Generation for a pin about to be installed: strictly above every one issued before, and recorded as issued in this tx.
pub fn next_pin_generation(tx: &mut Tx, agent_id: &str, proposed: u64) -> Result<u64, Rejection> {
    let generation = proposed.max(pin_floor(tx, agent_id)? + 1);
    record_issued_pin(tx, agent_id, generation)?;
    Ok(generation)
}

pub async fn revoke_token(daemon: &AkortDaemon, token_id: &str) -> Result<bool, McpError> {
    if token_id.is_empty() {
        return Err(McpError::InvalidArgument("token_id is required".into()));
    }
    let token_id = token_id.to_owned();
    let changed = daemon
        .host(move |tx| revoke_token_in_tx(tx, &token_id))
        .await
        .map_err(McpError::from)?
        .map_err(|rej| McpError::from_issue(rej.issue()))?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::fixture::{at, ids};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("akort-mcp-auth-{label}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open_seeded(dir: &TempDir) -> Arc<AkortDaemon> {
        AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open seeded daemon")
    }

    #[tokio::test]
    async fn mint_and_verify_agent_token_roundtrip() {
        let dir = TempDir::new("roundtrip");
        let daemon = open_seeded(&dir);
        let authority = McpTokenAuthority::new().expect("new authority");

        let minted = authority
            .mint_agent_token(
                &daemon,
                MintTokenSpec {
                    agent_id: "agent-w001".into(),
                    role_key: "implementer".into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: 1,
                    pin_generation: 1,
                },
            )
            .await
            .expect("mint token");

        let parsed_uuid = uuid::Uuid::parse_str(&minted.token_id).expect("uuidv7 token_id");
        assert_eq!(parsed_uuid.get_version_num(), 7);
        let (parsed_id, mac_hex) =
            authz::parse_agent_bearer(minted.bearer()).expect("parse minted bearer");
        assert_eq!(parsed_id, minted.token_id);
        assert_eq!(mac_hex.len(), 64);

        let actor = authority
            .verify_agent_token(&daemon, minted.bearer())
            .await
            .expect("verify minted token");
        assert_eq!(actor.device, authz::agent_device_id("agent-w001"));
        assert_eq!(
            actor.kind,
            ActorKind::Agent {
                token_id: minted.token_id.clone(),
                agent_id: "agent-w001".into(),
                role_key: "implementer".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: 1,
            }
        );

        let tid = minted.token_id.clone();
        let (stored_digest, revoked): (String, i64) = daemon
            .query_ledger(move |conn| {
                conn.query_row(
                    "SELECT secret_digest, revoked FROM agent_tokens WHERE token_id = ?1",
                    params![tid],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(Into::into)
            })
            .await
            .expect("query agent_tokens");
        assert_eq!(stored_digest, authz::token_digest_hex(minted.bearer()));
        assert_eq!(revoked, 0);

        daemon.shutdown();
    }

    #[tokio::test]
    async fn verify_rejects_wrong_boot_key_tampered_mac_and_malformed_bearers() {
        let dir = TempDir::new("tamper");
        let daemon = open_seeded(&dir);
        let authority_a = McpTokenAuthority::from_key([0x11; 32]);
        let authority_b = McpTokenAuthority::from_key([0x22; 32]);

        let minted = authority_a
            .mint_agent_token(
                &daemon,
                MintTokenSpec {
                    agent_id: "agent-w001".into(),
                    role_key: "implementer".into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: 1,
                    pin_generation: 1,
                },
            )
            .await
            .expect("mint token");

        let wrong_key = authority_b
            .verify_agent_token(&daemon, minted.bearer())
            .await
            .expect_err("different boot key must reject token");
        assert_eq!(wrong_key.code(), "UNAUTHENTICATED");

        let mut tampered = minted.bearer().to_owned();
        let last = tampered.pop().expect("non-empty bearer");
        tampered.push(if last == '0' { '1' } else { '0' });
        let tampered_err = authority_a
            .verify_agent_token(&daemon, &tampered)
            .await
            .expect_err("tampered MAC must fail");
        assert_eq!(tampered_err.code(), "UNAUTHENTICATED");

        for bad in [
            "",
            "not-a-bearer",
            "akort-agent:only-id",
            "akort-agent:tok:deadbeef",
            &minted.bearer().to_ascii_uppercase(),
        ] {
            let err = authority_a
                .verify_agent_token(&daemon, bad)
                .await
                .expect_err("malformed bearer must fail");
            assert_eq!(err.code(), "UNAUTHENTICATED");
        }

        daemon.shutdown();
    }

    #[tokio::test]
    async fn revocation_and_fence_advancement_block_previously_valid_tokens() {
        let dir = TempDir::new("revoke-fences");
        let daemon = open_seeded(&dir);
        let authority = McpTokenAuthority::new().expect("new authority");

        let spec = MintTokenSpec {
            agent_id: "agent-w001".into(),
            role_key: "implementer".into(),
            mission_id: ids::MISSION_LIVE.into(),
            owner_epoch: 1,
            pin_generation: 1,
        };
        let tok_one = authority
            .mint_agent_token(&daemon, spec.clone())
            .await
            .expect("mint tok 1");
        let tok_two = authority
            .mint_agent_token(&daemon, spec.clone())
            .await
            .expect("mint tok 2");
        let tok_three = authority
            .mint_agent_token(&daemon, spec)
            .await
            .expect("mint tok 3");

        assert!(
            revoke_token(&daemon, &tok_one.token_id)
                .await
                .expect("revoke tok 1")
        );
        assert!(
            !revoke_token(&daemon, &tok_one.token_id)
                .await
                .expect("idempotent revoke")
        );
        assert_eq!(
            authority
                .verify_agent_token(&daemon, tok_one.bearer())
                .await
                .expect_err("revoked token denied")
                .code(),
            "PERMISSION_DENIED"
        );
        authority
            .verify_agent_token(&daemon, tok_two.bearer())
            .await
            .expect("unrevoked sibling token still valid");

        daemon
            .host(|tx| {
                tx.internal()
                    .missions
                    .get_mut(ids::MISSION_LIVE)
                    .expect("live mission")
                    .owner_epoch = 2;
                Ok(())
            })
            .await
            .expect("host")
            .expect("bump epoch");
        assert_eq!(
            authority
                .verify_agent_token(&daemon, tok_two.bearer())
                .await
                .expect_err("stale owner_epoch denied")
                .code(),
            "PERMISSION_DENIED"
        );

        daemon
            .host(|tx| {
                tx.internal()
                    .missions
                    .get_mut(ids::MISSION_LIVE)
                    .expect("live mission")
                    .owner_epoch = 1;
                if let Some(mut pin) = tx.get::<v1::Pin>("agent-w001").cloned() {
                    pin.generation = 2;
                    tx.put(pin);
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("bump pin_generation");
        assert_eq!(
            authority
                .verify_agent_token(&daemon, tok_two.bearer())
                .await
                .expect_err("stale pin_generation denied")
                .code(),
            "PERMISSION_DENIED"
        );

        daemon
            .host(|tx| {
                if let Some(mut pin) = tx.get::<v1::Pin>("agent-w001").cloned() {
                    pin.generation = 1;
                    tx.put(pin);
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("restore pin_generation");
        authority
            .verify_agent_token(&daemon, tok_three.bearer())
            .await
            .expect("valid again once fences match");

        let revoked_count = revoke_agent_tokens(&daemon, "agent-w001")
            .await
            .expect("revoke all agent tokens");
        assert_eq!(revoked_count, 2);
        assert_eq!(
            authority
                .verify_agent_token(&daemon, tok_two.bearer())
                .await
                .expect_err("tok_two revoked")
                .code(),
            "PERMISSION_DENIED"
        );
        assert_eq!(
            authority
                .verify_agent_token(&daemon, tok_three.bearer())
                .await
                .expect_err("tok_three revoked")
                .code(),
            "PERMISSION_DENIED"
        );

        daemon.shutdown();
    }

    fn w001_spec(pin_generation: u64) -> MintTokenSpec {
        MintTokenSpec {
            agent_id: "agent-w001".into(),
            role_key: "implementer".into(),
            mission_id: ids::MISSION_LIVE.into(),
            owner_epoch: 1,
            pin_generation,
        }
    }

    fn live_pin_generation(daemon: &AkortDaemon) -> Option<u64> {
        daemon.read(|s| s.get::<v1::Pin>("agent-w001").map(|pin| pin.generation))
    }

    #[tokio::test]
    async fn in_tx_revocation_commits_with_the_caller_and_rolls_back_with_it() {
        let dir = TempDir::new("revoke-in-tx");
        let daemon = open_seeded(&dir);
        let authority = McpTokenAuthority::new().expect("new authority");
        let generation = live_pin_generation(&daemon).expect("fixture pin");
        let minted = authority
            .mint_agent_token(&daemon, w001_spec(generation))
            .await
            .expect("mint");

        let rejected = daemon
            .host(|tx| {
                revoke_agent_tokens_in_tx(tx, "agent-w001")?;
                Err::<(), _>(crate::error::issue(v1::IssueCode::GateBlocked))
            })
            .await
            .expect("host");
        assert!(rejected.is_err());
        authority
            .verify_agent_token(&daemon, minted.bearer())
            .await
            .expect("rejected transaction leaves bearer live");

        let revoked = daemon
            .host(|tx| revoke_agent_tokens_in_tx(tx, "agent-w001"))
            .await
            .expect("host")
            .expect("revoke");
        assert_eq!(revoked, 1);
        assert_eq!(
            authority
                .verify_agent_token(&daemon, minted.bearer())
                .await
                .expect_err("revoked bearer denied")
                .code(),
            "PERMISSION_DENIED"
        );

        daemon.shutdown();
    }

    #[tokio::test]
    async fn repin_after_pin_deletion_never_reuses_an_issued_generation() {
        let dir = TempDir::new("repin-monotonic");
        let daemon = open_seeded(&dir);
        let authority = McpTokenAuthority::new().expect("new authority");
        let generation = live_pin_generation(&daemon).expect("fixture pin");
        let old = authority
            .mint_agent_token(&daemon, w001_spec(generation))
            .await
            .expect("mint");

        let repinned = daemon
            .host(|tx| {
                let mut pin = tx.remove::<v1::Pin>("agent-w001").expect("live pin");
                assert_eq!(pin_floor(tx, "agent-w001")?, pin.generation);
                pin.generation = next_pin_generation(tx, "agent-w001", 1)?;
                tx.put(pin.clone());
                Ok(pin.generation)
            })
            .await
            .expect("host")
            .expect("repin");
        assert_eq!(repinned, generation + 1);
        assert_eq!(
            authority
                .verify_agent_token(&daemon, old.bearer())
                .await
                .expect_err("pre-deletion bearer denied after repin")
                .code(),
            "PERMISSION_DENIED"
        );
        authority
            .mint_agent_token(&daemon, w001_spec(repinned))
            .await
            .expect("mint at new generation");
        let proposed_above = daemon
            .host(move |tx| next_pin_generation(tx, "agent-w001", repinned + 5))
            .await
            .expect("host")
            .expect("next");
        assert_eq!(proposed_above, repinned + 5);

        daemon.shutdown();
    }

    #[tokio::test]
    async fn released_pin_generation_is_never_reissued_even_without_a_bearer() {
        let dir = TempDir::new("pin-mark-no-bearer");
        let daemon = open_seeded(&dir);
        let installed = daemon
            .host(|tx| {
                let mut pin = tx.get::<v1::Pin>("agent-w001").cloned().expect("live pin");
                pin.generation = next_pin_generation(tx, "agent-w001", 1)?;
                tx.put(pin.clone());
                Ok(pin.generation)
            })
            .await
            .expect("host")
            .expect("install");
        let released = daemon
            .host(|tx| {
                tx.remove::<v1::Pin>("agent-w001");
                next_pin_generation(tx, "agent-w001", 1)
            })
            .await
            .expect("host")
            .expect("repin after release");
        assert!(
            released > installed,
            "a pin released before any bearer was minted must not be reissued"
        );
        let minted: i64 = daemon
            .query_ledger(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM agent_tokens WHERE agent_id = 'agent-w001'",
                    [],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .expect("count tokens");
        assert_eq!(minted, 0, "the mark, not a bearer, carries the guarantee");
        daemon.shutdown();
        drop(daemon);

        let reopened = open_seeded(&dir);
        let after_reload = reopened
            .host(|tx| next_pin_generation(tx, "agent-w001", 1))
            .await
            .expect("host")
            .expect("next");
        assert!(after_reload > released);
        reopened.shutdown();
    }

    #[tokio::test]
    async fn a_mint_on_a_legacy_agent_never_initialises_the_mark_below_its_history() {
        let dir = TempDir::new("mint-before-repin");
        let daemon = open_seeded(&dir);
        let authority = McpTokenAuthority::new().expect("new authority");
        let live = live_pin_generation(&daemon).expect("fixture pin");
        let released = live + 4;
        daemon
            .host(move |tx| {
                tx.internal()
                    .agents
                    .get_mut("agent-w001")
                    .expect("meta")
                    .pin_high_water = 0;
                let event = v1::RouteEvent {
                    r#ref: Some(tx.make_ref("route_events", "legacy-released", 1)),
                    agent_id: "agent-w001".into(),
                    pin_generation: released,
                    ..Default::default()
                };
                tx.put(event);
                Ok(())
            })
            .await
            .expect("host")
            .expect("legacy history");

        authority
            .mint_agent_token(&daemon, w001_spec(live))
            .await
            .expect("routine launch mint at the live pin");
        let repinned = daemon
            .host(|tx| {
                tx.remove::<v1::Pin>("agent-w001");
                next_pin_generation(tx, "agent-w001", 1)
            })
            .await
            .expect("host")
            .expect("repin");
        assert!(
            repinned > released,
            "{repinned} reissues a generation history shows released at {released}"
        );
        daemon.shutdown();
    }

    #[tokio::test]
    async fn mint_in_tx_supersedes_older_bearers_and_rolls_back_with_its_tx() {
        let dir = TempDir::new("mint-in-tx");
        let daemon = open_seeded(&dir);
        let authority = Arc::new(McpTokenAuthority::new().expect("new authority"));
        let generation = live_pin_generation(&daemon).expect("fixture pin");
        let older = authority
            .mint_agent_token(&daemon, w001_spec(generation))
            .await
            .expect("older");

        let (a, spec) = (authority.clone(), w001_spec(generation));
        let rolled_back = daemon
            .host(move |tx| {
                a.mint_superseding_in_tx(tx, &spec).expect("mint");
                Err::<(), _>(crate::error::issue(v1::IssueCode::GateBlocked))
            })
            .await
            .expect("host");
        assert!(rolled_back.is_err());
        authority
            .verify_agent_token(&daemon, older.bearer())
            .await
            .expect("a rolled-back mint supersedes nothing");

        let (a, spec) = (authority.clone(), w001_spec(generation));
        let newest = daemon
            .host(move |tx| Ok(a.mint_superseding_in_tx(tx, &spec)))
            .await
            .expect("host")
            .expect("tx")
            .expect("mint");
        assert_eq!(
            authority
                .verify_agent_token(&daemon, older.bearer())
                .await
                .expect_err("superseded")
                .code(),
            "PERMISSION_DENIED"
        );
        authority
            .verify_agent_token(&daemon, newest.bearer())
            .await
            .expect("newest verifies");
        daemon.shutdown();
    }

    #[tokio::test]
    async fn pin_generation_high_water_survives_reload_without_a_pin() {
        let dir = TempDir::new("high-water-reload");
        let daemon = open_seeded(&dir);
        McpTokenAuthority::new()
            .expect("new authority")
            .mint_agent_token(&daemon, w001_spec(7))
            .await
            .expect("mint");
        daemon
            .host(|tx| {
                tx.remove::<v1::Pin>("agent-w001");
                Ok(())
            })
            .await
            .expect("host")
            .expect("drop pin");
        daemon.shutdown();
        drop(daemon);

        let reopened = open_seeded(&dir);
        assert_eq!(live_pin_generation(&reopened), None);
        let next = reopened
            .host(|tx| next_pin_generation(tx, "agent-w001", 1))
            .await
            .expect("host")
            .expect("next");
        assert_eq!(next, 8);

        reopened.shutdown();
    }

    #[tokio::test]
    async fn mint_validates_fields_and_debug_redacts_secrets() {
        let dir = TempDir::new("validate");
        let daemon = open_seeded(&dir);
        let authority = McpTokenAuthority::from_key([0xab; 32]);
        assert!(!format!("{authority:?}").contains("ab"));

        let bad_specs = [
            MintTokenSpec {
                agent_id: "".into(),
                role_key: "implementer".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: 1,
            },
            MintTokenSpec {
                agent_id: "agent:colon".into(),
                role_key: "implementer".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: 1,
            },
            MintTokenSpec {
                agent_id: "agent-w001".into(),
                role_key: "unknown_role".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: 1,
            },
            MintTokenSpec {
                agent_id: "agent-w001".into(),
                role_key: "implementer".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 0,
                pin_generation: 1,
            },
        ];
        for spec in bad_specs {
            let err = authority
                .mint_agent_token(&daemon, spec)
                .await
                .expect_err("invalid spec rejected");
            assert_eq!(err.code(), "INVALID_ARGUMENT");
        }

        let minted = authority
            .mint_agent_token(
                &daemon,
                MintTokenSpec {
                    agent_id: "agent-w001".into(),
                    role_key: "implementer".into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: 1,
                    pin_generation: 1,
                },
            )
            .await
            .expect("mint valid");
        let debug = format!("{minted:?}");
        assert!(debug.contains("[redacted]"));
        assert!(!debug.contains(minted.bearer()));

        daemon.shutdown();
    }
}
