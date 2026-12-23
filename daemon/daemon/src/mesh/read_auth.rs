//! T6 · S5 gateway and destination reads: challenges, one-shot nonces, cache grants, eviction.

use std::sync::Arc;

use akort_mesh::canon::{self, DestinationBinding, GatewayBinding};
use ed25519_dalek::SigningKey;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tonic::Status;

use super::{ChannelBinding, ConnCtx, MeshRuntime, Scope, Transport};
use crate::authz::ActorKind;
use crate::daemon::{Actor, AkortDaemon};
use crate::v1;

/// Upper bound on any nonce, challenge or grant lifetime (§(f)).
pub const READ_STORE_TTL_MS: u64 = 15 * 60 * 1_000;
pub const MAX_PROOF_TTL_MS: u64 = 5 * 60 * 1_000;
pub const CHALLENGE_TTL_MS: u64 = 2 * 60 * 1_000;
pub const GRANT_TTL_MS: u64 = READ_STORE_TTL_MS;
pub const SWEEP_LIMIT: u32 = 1_000;
const MAX_ISSUED_SKEW_MS: u64 = 30_000;
const NONCE_LEN: std::ops::RangeInclusive<usize> = 16..=64;

/// What a read proof must sign besides identity and channel: the call and the scope it needs.
#[derive(Debug, Clone, Copy)]
pub struct ReadRequest<'a> {
    pub method: &'a str,
    pub request_sha256: &'a [u8; 32],
    pub scope: Scope,
    /// From the one helper for this read kind (`*_scope_digest` below); the proof must sign exactly it.
    pub scope_digest: &'a [u8; 32],
}

fn target_scope<'a>(
    collection: &'a str,
    filter: &'a str,
    target: Option<&'a v1::Target>,
) -> canon::SubscribeScope<'a> {
    canon::SubscribeScope {
        collection,
        filter,
        environment_id: target.map_or("", |t| t.environment_id.as_str()),
        project_id: target.and_then(|t| t.project_id.as_deref()),
        mission_id: target.and_then(|t| t.mission_id.as_deref()),
        node_id: target.and_then(|t| t.node_id.as_deref()),
        thread_id: target.and_then(|t| t.thread_id.as_deref()),
        turn_id: target.and_then(|t| t.turn_id.as_deref()),
        entity_id: target.and_then(|t| t.entity_id.as_deref()),
    }
}

/// `SyncEvents`: collection, filter and the full target; `owner_epoch` fences writes, not read scope.
pub fn subscribe_request_scope_digest(request: &v1::SubscribeRequest) -> [u8; 32] {
    canon::subscribe_scope_digest(&target_scope(
        &request.collection,
        &request.filter,
        request.target.as_ref(),
    ))
}

/// `StreamRemoteCommandLogs`: one command's logs; cursor and fences are bound by `request_sha256`.
pub fn remote_command_logs_scope_digest(
    environment_id: &str,
    request: &v1::RemoteCommandLogRequest,
) -> [u8; 32] {
    canon::subscribe_scope_digest(&canon::SubscribeScope {
        collection: "remote_command_logs",
        environment_id,
        entity_id: Some(&request.command_id),
        ..Default::default()
    })
}

/// Forwarded `GetReceipt`: one device's receipt for one request id.
pub fn receipt_scope_digest(query: &v1::ReceiptQuery) -> [u8; 32] {
    canon::subscribe_scope_digest(&canon::SubscribeScope {
        collection: "receipts",
        filter: &query.device_id,
        environment_id: &query.environment_id,
        entity_id: Some(&query.client_request_id),
        ..Default::default()
    })
}

/// A consumed, verified read proof; `authz_epoch` was read before verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadAuthorized {
    pub device_id: String,
    pub principal_id: String,
    pub destination_env_id: String,
    pub interest_scope_digest: [u8; 32],
    pub expires_at_ms: u64,
    pub authz_epoch: u64,
}

impl ReadAuthorized {
    pub fn is_current(&self, runtime: &MeshRuntime) -> bool {
        runtime.authz_epoch(&self.device_id) == self.authz_epoch
    }

    pub fn interest_scope(&self) -> String {
        hex::encode(self.interest_scope_digest)
    }
}

/// A destination-signed `CacheReadGrant` this host verified under `authz_epoch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedGrant {
    pub device_id: String,
    pub principal_id: String,
    pub interest_scope: String,
    pub grant_expires_at_ms: u64,
    pub owner_epoch: u64,
    pub authz_epoch: u64,
}

impl VerifiedGrant {
    /// Re-checked at emission: frames stop at `grant_expires_at` or on any authz epoch move.
    pub fn is_current(&self, runtime: &MeshRuntime, now_ms: u64) -> bool {
        now_ms < self.grant_expires_at_ms
            && runtime.authz_epoch(&self.device_id) == self.authz_epoch
    }
}

#[derive(Debug, Clone, Copy)]
pub struct GatewayReadRequest<'a> {
    pub gateway_read_proof: Option<&'a v1::DeviceReadProof>,
    pub read_proof: Option<&'a v1::DeviceReadProof>,
    pub read: ReadRequest<'a>,
    /// Live tails always go upstream, even when a cached grant exists.
    pub live_tail: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayRead {
    Hit {
        authorized: ReadAuthorized,
        grant: VerifiedGrant,
    },
    /// Relay upstream with the request's `read_proof`, which the destination binds and consumes.
    Upstream { authorized: ReadAuthorized },
}

fn denied(reason: &str) -> Status {
    Status::permission_denied(reason.to_owned())
}

fn sql_status(error: rusqlite::Error) -> Status {
    Status::internal(format!("read auth store: {error}"))
}

fn now_ms(runtime: &MeshRuntime) -> u64 {
    u64::try_from(runtime.clock().now_ms()).unwrap_or(0)
}

fn bytes32(bytes: &[u8], field: &str) -> Result<[u8; 32], Status> {
    bytes
        .try_into()
        .map_err(|_| Status::invalid_argument(format!("{field} must be 32 bytes")))
}

async fn on_writer<R: Send + 'static>(
    daemon: &AkortDaemon,
    decide: impl FnOnce(&Connection) -> Result<R, Status> + Send + 'static,
) -> Result<R, Status> {
    let refusal = Arc::new(parking_lot::Mutex::new(None));
    let slot = refusal.clone();
    let outcome = daemon
        .host(move |tx| {
            decide(tx.sql()).map_err(|status| {
                *slot.lock() = Some(status);
                crate::error::issue(v1::IssueCode::PermissionDenied)
            })
        })
        .await?;
    // Any refusal rolls the writer transaction back, so no challenge or nonce is half-consumed.
    outcome.map_err(|rejection| {
        refusal
            .lock()
            .take()
            .unwrap_or_else(|| crate::error::issue_status(rejection))
    })
}

/// Shape, freshness, request binding, device grant and signature; never touches the nonce store.
fn verify_signed(
    runtime: &MeshRuntime,
    now: u64,
    proof: &v1::DeviceReadProof,
    read: ReadRequest<'_>,
) -> Result<ReadAuthorized, Status> {
    let authz_epoch = runtime.authz_epoch(&proof.device_id);
    if proof.device_id.is_empty() || proof.principal_id.is_empty() {
        return Err(Status::invalid_argument("read proof names no device"));
    }
    if proof.method != read.method || proof.request_sha256.as_slice() != read.request_sha256 {
        return Err(denied("read proof does not cover this request"));
    }
    if !NONCE_LEN.contains(&proof.read_nonce.len()) {
        return Err(Status::invalid_argument("read_nonce must be 16..=64 bytes"));
    }
    let interest_scope_digest = bytes32(&proof.interest_scope_digest, "interest_scope_digest")?;
    if interest_scope_digest != *read.scope_digest {
        return Err(denied(
            "read proof interest scope is not the subscribed scope",
        ));
    }
    let channel_binding_hash = bytes32(&proof.channel_binding_hash, "channel_binding_hash")?;
    let stamp = |ts: Option<&prost_types::Timestamp>| {
        ts.ok_or_else(|| Status::invalid_argument("read proof timestamps are required"))
            .and_then(|ts| {
                canon::timestamp_ms(ts).map_err(|e| Status::invalid_argument(e.to_string()))
            })
    };
    let issued_at_ms = stamp(proof.issued_at.as_ref())?;
    let expires_at_ms = stamp(proof.expires_at.as_ref())?;
    if issued_at_ms > now.saturating_add(MAX_ISSUED_SKEW_MS)
        || expires_at_ms <= issued_at_ms
        || expires_at_ms - issued_at_ms > MAX_PROOF_TTL_MS
    {
        return Err(denied("read proof validity window is invalid"));
    }
    canon::check_unexpired(now, expires_at_ms).map_err(|_| denied("read proof expired"))?;
    let grant = runtime
        .device_grant(&proof.device_id)
        .filter(|grant| !grant.revoked)
        .ok_or_else(|| denied("device is unknown or revoked"))?;
    if grant.principal_id != proof.principal_id {
        return Err(denied("read proof principal does not match the device"));
    }
    if !grant.scopes.contains(read.scope) {
        return Err(denied("device lacks the scope for this read"));
    }
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: &proof.device_id,
        principal_id: &proof.principal_id,
        destination_env_id: &proof.destination_env_id,
        method: &proof.method,
        request_sha256: read.request_sha256,
        subscription_id: proof.subscription_id.as_deref(),
        interest_scope_digest: &interest_scope_digest,
        channel_binding_hash: &channel_binding_hash,
        read_nonce: &proof.read_nonce,
        issued_at_ms,
        expires_at_ms,
    });
    canon::verify(&grant.ed25519_pub, &message, &proof.device_ed25519_sig)
        .map_err(|_| denied("read proof signature does not verify"))?;
    Ok(ReadAuthorized {
        device_id: proof.device_id.clone(),
        principal_id: proof.principal_id.clone(),
        destination_env_id: proof.destination_env_id.clone(),
        interest_scope_digest,
        expires_at_ms,
        authz_epoch,
    })
}

/// One use per `(device_id, read_nonce)`, across every connection and interest set.
fn consume_nonce(
    sql: &Connection,
    proof: &v1::DeviceReadProof,
    expires_at_ms: u64,
) -> Result<(), Status> {
    let inserted = sql
        .prepare_cached(
            "INSERT OR IGNORE INTO read_nonce_seen
               (device_id, read_nonce, channel_binding_hash, interest_scope_digest, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .and_then(|mut stmt| {
            stmt.execute(params![
                proof.device_id,
                proof.read_nonce,
                proof.channel_binding_hash,
                proof.interest_scope_digest,
                expires_at_ms as i64
            ])
        })
        .map_err(sql_status)?;
    match inserted {
        1 => Ok(()),
        _ => Err(denied("read nonce already used")),
    }
}

fn consume_challenge(
    sql: &Connection,
    proof: &v1::DeviceReadProof,
    now: u64,
) -> Result<(), Status> {
    let deleted = sql
        .prepare_cached(
            "DELETE FROM read_challenges
             WHERE nonce = ?1 AND device_id = ?2 AND destination_env_id = ?3 AND expires_at > ?4",
        )
        .and_then(|mut stmt| {
            stmt.execute(params![
                proof.read_nonce,
                proof.device_id,
                proof.destination_env_id,
                now as i64
            ])
        })
        .map_err(sql_status)?;
    match deleted {
        1 => Ok(()),
        _ => Err(denied("read challenge is unknown, used or expired")),
    }
}

fn live_peer_pub(sql: &Connection, env_id: &str) -> Result<Option<[u8; 32]>, Status> {
    let row: Option<Vec<u8>> = sql
        .prepare_cached("SELECT ed25519_pub FROM mesh_peer_pins WHERE env_id = ?1 AND revoked = 0")
        .and_then(|mut stmt| stmt.query_row(params![env_id], |row| row.get(0)).optional())
        .map_err(sql_status)?;
    row.map(|key| bytes32(&key, "peer ed25519_pub")).transpose()
}

/// Destination: hands a single-use nonce to a live relaying peer or to the device itself.
pub async fn issue_read_challenge(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::IssueReadChallengeRequest,
) -> Result<v1::IssueReadChallengeResponse, Status> {
    if request.destination_env_id != daemon.environment_id() {
        return Err(Status::not_found("environment is not served by this host"));
    }
    let runtime = daemon.mesh().clone();
    let ctx = ctx.clone();
    on_writer(daemon, move |sql| {
        let grant = runtime
            .device_grant(&request.device_id)
            .filter(|grant| !grant.revoked)
            .ok_or_else(|| denied("device is unknown or revoked"))?;
        let issuer = challenge_issuer(&runtime, &ctx, &grant.x25519_pub)
            .ok_or_else(|| denied("caller may not request read challenges"))?;
        let random: [u8; CHALLENGE_RANDOM_LEN] = rand::random();
        let nonce = [
            random.as_slice(),
            &challenge_tag(&random, &request.device_id, &issuer),
        ]
        .concat();
        let expires_at_ms = now_ms(&runtime) + CHALLENGE_TTL_MS;
        sql.prepare_cached(
            "INSERT INTO read_challenges (nonce, device_id, destination_env_id, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .and_then(|mut stmt| {
            stmt.execute(params![
                nonce.as_slice(),
                request.device_id,
                request.destination_env_id,
                expires_at_ms as i64
            ])
        })
        .map_err(sql_status)?;
        Ok(v1::IssueReadChallengeResponse {
            challenge: Some(v1::ReadChallenge {
                nonce: nonce.to_vec(),
                device_id: request.device_id,
                destination_env_id: request.destination_env_id,
                expires_at: canon::timestamp_from_ms(expires_at_ms).ok(),
            }),
        })
    })
    .await
}

/// The authenticated channel a challenge is issued to: a live relaying peer, or the device itself.
fn challenge_issuer(
    runtime: &MeshRuntime,
    ctx: &ConnCtx,
    device_x25519: &[u8; 32],
) -> Option<Vec<u8>> {
    if let Some(peer) = ctx
        .mesh_peer
        .as_ref()
        .filter(|peer| runtime.is_live_peer(peer))
    {
        return Some(
            [
                b"peer\0".as_slice(),
                peer.env_id.as_bytes(),
                b"\0",
                &peer.noise_static,
            ]
            .concat(),
        );
    }
    (ctx.transport == Transport::CoordNoise && ctx.device_static.as_ref() == Some(device_x25519))
        .then(|| [b"device\0".as_slice(), device_x25519].concat())
}

const CHALLENGE_RANDOM_LEN: usize = 32;
const CHALLENGE_TAG_LEN: usize = 16;

/// `nonce = random ‖ SHA-256(label ‖ device ‖ random ‖ issuer)[..16]`: redeemable only by the same issuer and device.
fn challenge_tag(random: &[u8], device_id: &str, issuer: &[u8]) -> [u8; CHALLENGE_TAG_LEN] {
    let mut digest = Sha256::new();
    for part in [
        b"akort-read-challenge-v1".as_slice(),
        device_id.as_bytes(),
        random,
        issuer,
    ] {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part);
    }
    let mut tag = [0; CHALLENGE_TAG_LEN];
    tag.copy_from_slice(&digest.finalize()[..CHALLENGE_TAG_LEN]);
    tag
}

fn challenge_bound_to(nonce: &[u8], device_id: &str, issuer: &[u8]) -> bool {
    nonce.len() == CHALLENGE_RANDOM_LEN + CHALLENGE_TAG_LEN && {
        let (random, tag) = nonce.split_at(CHALLENGE_RANDOM_LEN);
        bool::from(tag.ct_eq(&challenge_tag(random, device_id, issuer)))
    }
}

/// Destination: verifies an `h_cd`-bound proof and consumes its challenge and nonce in one writer transaction.
pub async fn verify_read_proof(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    caller: &Actor,
    proof: &v1::DeviceReadProof,
    read: ReadRequest<'_>,
) -> Result<ReadAuthorized, Status> {
    if proof.destination_env_id != daemon.environment_id() {
        return Err(denied("read proof names another destination"));
    }
    let runtime = daemon.mesh().clone();
    let ctx = ctx.clone();
    let caller = caller.clone();
    let proof = proof.clone();
    let (method, request_sha256, scope, scope_digest) = (
        read.method.to_owned(),
        *read.request_sha256,
        read.scope,
        *read.scope_digest,
    );
    on_writer(daemon, move |sql| {
        let read = ReadRequest {
            method: &method,
            request_sha256: &request_sha256,
            scope,
            scope_digest: &scope_digest,
        };
        let now = now_ms(&runtime);
        let authorized = verify_signed(&runtime, now, &proof, read)?;
        if let Some(bound) = direct_tls_binding(&ctx, &caller, &authorized) {
            if proof.channel_binding_hash != bound {
                return Err(denied(
                    "read proof is not bound to this destination channel",
                ));
            }
            consume_nonce(sql, &proof, authorized.expires_at_ms)?;
            return Ok(authorized);
        }
        let grant = runtime
            .device_grant(&authorized.device_id)
            .ok_or_else(|| denied("device is unknown or revoked"))?;
        let issuer = challenge_issuer(&runtime, &ctx, &grant.x25519_pub)
            .ok_or_else(|| denied("caller may not relay reads for this device"))?;
        let challenge = canon::h_cd(DestinationBinding::DestChallenge(&proof.read_nonce));
        let noise = match (ctx.transport, ctx.binding) {
            (Transport::CoordNoise, ChannelBinding::Noise(hash))
                if ctx.device_static == Some(grant.x25519_pub) =>
            {
                Some(canon::h_cd(DestinationBinding::NoiseHandshake(&hash)))
            }
            _ => None,
        };
        if proof.channel_binding_hash == challenge {
            if !challenge_bound_to(&proof.read_nonce, &authorized.device_id, &issuer) {
                return Err(denied("read challenge was issued to another channel"));
            }
            consume_challenge(sql, &proof, now)?;
        } else if noise.is_none_or(|noise| proof.channel_binding_hash != noise) {
            return Err(denied(
                "read proof is not bound to this destination channel",
            ));
        }
        consume_nonce(sql, &proof, authorized.expires_at_ms)?;
        Ok(authorized)
    })
    .await
}

/// A device on its own pinned-TLS connection to this host proves over that exporter (`h_cg`, this host terminates it).
fn direct_tls_binding(
    ctx: &ConnCtx,
    caller: &Actor,
    authorized: &ReadAuthorized,
) -> Option<[u8; 32]> {
    match (ctx.transport, ctx.binding, &ctx.mesh_peer) {
        (Transport::Tls, ChannelBinding::TlsExporter(exporter), None)
            if matches!(caller.kind, ActorKind::Device)
                && caller.device == authorized.device_id
                && caller.principal == authorized.principal_id =>
        {
            Some(canon::h_cg(GatewayBinding::TlsExporter(&exporter)))
        }
        _ => None,
    }
}

/// Destination: signs the `CacheReadGrant` a gateway may serve from cache until it expires.
pub fn sign_cache_read_grant(
    signer: &SigningKey,
    authorized: &ReadAuthorized,
    owner_epoch: u64,
    now_ms: u64,
) -> Result<v1::CacheReadGrant, Status> {
    let interest_scope = authorized.interest_scope();
    let grant_expires_at_ms = now_ms + GRANT_TTL_MS;
    let blob = canon::cache_read_grant(&canon::CacheReadGrantFields {
        device_id: &authorized.device_id,
        principal_id: &authorized.principal_id,
        interest_scope: &interest_scope,
        grant_expires_at_ms,
        owner_epoch,
    });
    Ok(v1::CacheReadGrant {
        device_id: authorized.device_id.clone(),
        principal_id: authorized.principal_id.clone(),
        interest_scope,
        grant_expires_at: Some(
            canon::timestamp_from_ms(grant_expires_at_ms)
                .map_err(|e| Status::internal(e.to_string()))?,
        ),
        owner_epoch,
        grant_signature: canon::sign(signer, &blob).to_vec(),
        grant_envelope_blob: blob.as_bytes().to_vec(),
    })
}

fn verify_grant_blob(
    blob: &[u8],
    signature: &[u8],
    destination_pub: &[u8; 32],
    authorized: &ReadAuthorized,
    now: u64,
) -> Option<VerifiedGrant> {
    let fields = canon::verify_cache_read_grant(blob, signature, destination_pub).ok()?;
    let interest_scope = authorized.interest_scope();
    let matches = fields.device_id == authorized.device_id
        && fields.principal_id == authorized.principal_id
        && fields.interest_scope == interest_scope;
    (matches && now < fields.grant_expires_at_ms).then(|| VerifiedGrant {
        device_id: fields.device_id.to_owned(),
        principal_id: fields.principal_id.to_owned(),
        interest_scope,
        grant_expires_at_ms: fields.grant_expires_at_ms,
        owner_epoch: fields.owner_epoch,
        authz_epoch: authorized.authz_epoch,
    })
}

/// Gateway: verifies a grant returned upstream against the destination's pin before it is cached.
pub async fn verify_upstream_grant(
    daemon: &Arc<AkortDaemon>,
    authorized: &ReadAuthorized,
    grant: &v1::CacheReadGrant,
) -> Result<VerifiedGrant, Status> {
    let authorized = authorized.clone();
    let grant = grant.clone();
    let runtime = daemon.mesh().clone();
    daemon
        .query_ledger(move |sql| Ok(upstream_grant(sql, &runtime, &authorized, &grant)))
        .await?
}

/// One cached projection row a verified grant authorizes serving.
#[derive(Debug, Clone, Copy)]
pub struct CacheRow<'a> {
    pub kind: &'a str,
    pub entity_id: &'a str,
    pub stream_epoch: &'a str,
    pub cursor: u64,
    pub body: &'a [u8],
}

/// Gateway: verifies the upstream grant and persists it with its row in one writer transaction.
pub async fn store_upstream_grant(
    daemon: &Arc<AkortDaemon>,
    authorized: &ReadAuthorized,
    grant: &v1::CacheReadGrant,
    row: CacheRow<'_>,
) -> Result<VerifiedGrant, Status> {
    let runtime = daemon.mesh().clone();
    let (authorized, grant) = (authorized.clone(), grant.clone());
    let (kind, entity_id, stream_epoch, cursor, body) = (
        row.kind.to_owned(),
        row.entity_id.to_owned(),
        row.stream_epoch.to_owned(),
        row.cursor,
        row.body.to_vec(),
    );
    on_writer(daemon, move |sql| {
        let verified = upstream_grant(sql, &runtime, &authorized, &grant)?;
        sql.prepare_cached(
            "INSERT OR REPLACE INTO peer_snapshot_cache
               (peer_env_id, device_id, principal_id, interest_scope, kind, entity_id, stream_epoch,
                cursor, cache_grant_expires_at, grant_envelope_blob, grant_signature, body)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )
        .and_then(|mut stmt| {
            stmt.execute(params![
                authorized.destination_env_id,
                verified.device_id,
                verified.principal_id,
                verified.interest_scope,
                kind,
                entity_id,
                stream_epoch,
                cursor as i64,
                verified.grant_expires_at_ms as i64,
                grant.grant_envelope_blob,
                grant.grant_signature,
                body
            ])
        })
        .map_err(sql_status)?;
        Ok(verified)
    })
    .await
}

/// The grant must verify under the live destination pin, and its plaintext fields must echo the signed blob.
fn upstream_grant(
    sql: &Connection,
    runtime: &MeshRuntime,
    authorized: &ReadAuthorized,
    grant: &v1::CacheReadGrant,
) -> Result<VerifiedGrant, Status> {
    let denied_grant = || denied("cache read grant does not verify against the destination pin");
    let key = live_peer_pub(sql, &authorized.destination_env_id)?.ok_or_else(denied_grant)?;
    let verified = verify_grant_blob(
        &grant.grant_envelope_blob,
        &grant.grant_signature,
        &key,
        authorized,
        now_ms(runtime),
    )
    .ok_or_else(denied_grant)?;
    let expires = grant.grant_expires_at.as_ref().map(canon::timestamp_ms);
    let echoed = grant.device_id == verified.device_id
        && grant.principal_id == verified.principal_id
        && grant.interest_scope == verified.interest_scope
        && grant.owner_epoch == verified.owner_epoch
        && expires == Some(Ok(verified.grant_expires_at_ms));
    echoed.then_some(verified).ok_or_else(denied_grant)
}

fn gateway_binding_hash(ctx: &ConnCtx) -> Result<[u8; 32], Status> {
    match ctx.binding {
        ChannelBinding::TlsExporter(exporter) => {
            Ok(canon::h_cg(GatewayBinding::TlsExporter(&exporter)))
        }
        ChannelBinding::Noise(hash) => Ok(canon::h_cg(GatewayBinding::NoiseHandshake(&hash))),
        ChannelBinding::Unbound => Err(denied("gateway reads need a channel-bound connection")),
    }
}

/// The freshest valid cached grant; rows whose grant no longer verifies are deleted.
fn cached_grant(
    sql: &Connection,
    destination_pub: &[u8; 32],
    authorized: &ReadAuthorized,
    now: u64,
) -> Result<Option<VerifiedGrant>, Status> {
    let key = params![
        authorized.destination_env_id,
        authorized.device_id,
        authorized.principal_id,
        authorized.interest_scope()
    ];
    let row: Option<(Vec<u8>, Vec<u8>)> = sql
        .prepare_cached(
            "SELECT grant_envelope_blob, grant_signature FROM peer_snapshot_cache
             WHERE peer_env_id = ?1 AND device_id = ?2 AND principal_id = ?3 AND interest_scope = ?4
               AND cache_grant_expires_at > ?5
             ORDER BY cache_grant_expires_at DESC LIMIT 1",
        )
        .and_then(|mut stmt| {
            stmt.query_row(params![key[0], key[1], key[2], key[3], now as i64], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()
        })
        .map_err(sql_status)?;
    let Some((blob, signature)) = row else {
        return Ok(None);
    };
    let verified = verify_grant_blob(&blob, &signature, destination_pub, authorized, now);
    if verified.is_none() {
        sql.prepare_cached(
            "DELETE FROM peer_snapshot_cache
             WHERE peer_env_id = ?1 AND device_id = ?2 AND principal_id = ?3 AND interest_scope = ?4
               AND grant_envelope_blob = ?5 AND grant_signature = ?6",
        )
        .and_then(|mut stmt| stmt.execute(params![key[0], key[1], key[2], key[3], blob, signature]))
        .map_err(sql_status)?;
    }
    Ok(verified)
}

/// Gateway: every call needs an `h_cg` proof; a miss or live tail also needs an upstream `read_proof`.
pub async fn authorize_gateway_read(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    actor: &Actor,
    request: GatewayReadRequest<'_>,
) -> Result<GatewayRead, Status> {
    let gateway_proof = request
        .gateway_read_proof
        .ok_or_else(|| Status::unauthenticated("gateway_read_proof is required"))?
        .clone();
    if gateway_proof.device_id != actor.device || gateway_proof.principal_id != actor.principal {
        return Err(denied("read proof does not belong to the caller"));
    }
    let expected = gateway_binding_hash(ctx)?;
    if gateway_proof.channel_binding_hash != expected {
        return Err(denied("gateway read proof is bound to another connection"));
    }
    if gateway_proof.destination_env_id == daemon.environment_id() {
        return Err(denied("gateway reads target a linked peer"));
    }
    let runtime = daemon.mesh().clone();
    let read_proof = request.read_proof.cloned();
    let live_tail = request.live_tail;
    let read = request.read;
    let (method, request_sha256, scope, scope_digest) = (
        read.method.to_owned(),
        *read.request_sha256,
        read.scope,
        *read.scope_digest,
    );
    on_writer(daemon, move |sql| {
        let read = ReadRequest {
            method: &method,
            request_sha256: &request_sha256,
            scope,
            scope_digest: &scope_digest,
        };
        let now = now_ms(&runtime);
        let authorized = verify_signed(&runtime, now, &gateway_proof, read)?;
        let destination_pub = live_peer_pub(sql, &authorized.destination_env_id)?
            .ok_or_else(|| Status::not_found("destination is not a linked peer"))?;
        consume_nonce(sql, &gateway_proof, authorized.expires_at_ms)?;
        if !live_tail && let Some(grant) = cached_grant(sql, &destination_pub, &authorized, now)? {
            return Ok(GatewayRead::Hit { authorized, grant });
        }
        let upstream = read_proof.ok_or_else(|| {
            Status::unauthenticated("cache miss needs a destination-bound read_proof")
        })?;
        let relayed = verify_signed(&runtime, now, &upstream, read)?;
        let same_read = relayed.device_id == authorized.device_id
            && relayed.destination_env_id == authorized.destination_env_id
            && relayed.interest_scope_digest == authorized.interest_scope_digest;
        if !same_read || upstream.channel_binding_hash == gateway_proof.channel_binding_hash {
            return Err(denied(
                "upstream read_proof is not a destination proof for this read",
            ));
        }
        Ok(GatewayRead::Upstream { authorized })
    })
    .await
}

/// Evicts every cached grant row of a device; run in the revoke, downgrade or grant-revoke transaction.
pub fn evict_device(sql: &Connection, device_id: &str) -> rusqlite::Result<usize> {
    sql.prepare_cached("DELETE FROM peer_snapshot_cache WHERE device_id = ?1")?
        .execute(params![device_id])
}

/// Evicts every cached row served by a peer; run in the unlink transaction.
pub fn evict_peer(sql: &Connection, peer_env_id: &str) -> rusqlite::Result<usize> {
    sql.prepare_cached("DELETE FROM peer_snapshot_cache WHERE peer_env_id = ?1")?
        .execute(params![peer_env_id])
}

/// One indexed sweep tick: at most `SWEEP_LIMIT` expired rows per store.
pub fn sweep_expired_sql(sql: &Connection, now_ms: u64) -> rusqlite::Result<usize> {
    let mut removed = 0;
    for table in ["read_challenges", "read_nonce_seen"] {
        removed += sql
            .prepare_cached(&format!(
                "DELETE FROM {table} WHERE rowid IN
                   (SELECT rowid FROM {table} WHERE expires_at <= ?1 ORDER BY expires_at LIMIT ?2)"
            ))?
            .execute(params![now_ms as i64, SWEEP_LIMIT])?;
    }
    Ok(removed)
}

pub async fn sweep_expired(daemon: &Arc<AkortDaemon>) -> Result<usize, Status> {
    let now = now_ms(daemon.mesh());
    on_writer(daemon, move |sql| {
        sweep_expired_sql(sql, now).map_err(sql_status)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::DaemonConfig;
    use crate::mesh::clock::FakeBootClock;
    use crate::mesh::{DeviceGrant, MeshPeer, PeerPin, ScopeSet, insert_device_key, pin_peer};

    const T0: i64 = 1_800_000_000_000;
    const METHOD: &str = "/akort.v1.EventStreamService/SyncEvents";
    const REQ: [u8; 32] = [42; 32];
    const DEVICE_X25519: [u8; 32] = [9; 32];
    const GW_NOISE: [u8; 32] = [5; 32];

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("akort-read-auth-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn device_key() -> SigningKey {
        SigningKey::from_bytes(&[3; 32])
    }

    fn dest_key() -> SigningKey {
        SigningKey::from_bytes(&[4; 32])
    }

    fn scope(collection: &str) -> [u8; 32] {
        canon::subscribe_scope_digest(&canon::SubscribeScope {
            collection,
            environment_id: "dest",
            ..Default::default()
        })
    }

    fn read(scope_digest: &[u8; 32]) -> ReadRequest<'_> {
        ReadRequest {
            method: METHOD,
            request_sha256: &REQ,
            scope: Scope::Read,
            scope_digest,
        }
    }

    fn pin(env_id: &str, ed25519_pub: [u8; 32], noise: [u8; 32]) -> PeerPin {
        PeerPin {
            env_id: env_id.into(),
            ed25519_pub,
            noise_x25519_pub: noise,
            sealing_x25519_pub: [0; 32],
            revoked: false,
        }
    }

    /// A daemon serving `env` that knows the device and pins `peer`.
    async fn open(
        dir: &TempDir,
        env: &str,
        clock: &Arc<FakeBootClock>,
        peer: PeerPin,
    ) -> Arc<AkortDaemon> {
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_environment(env, env)
                .with_mesh_clock(clock.clone()),
        )
        .expect("open daemon");
        let grant = DeviceGrant {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            ed25519_pub: device_key().verifying_key().to_bytes(),
            x25519_pub: DEVICE_X25519,
            scopes: ScopeSet::of(&[Scope::Read]),
            revoked: false,
        };
        daemon
            .host(move |tx| {
                insert_device_key(tx, &grant, b"cert", 0)?;
                pin_peer(tx, &peer, 0)
            })
            .await
            .expect("host")
            .expect("seed");
        daemon
    }

    fn proof(
        destination: &str,
        binding: [u8; 32],
        nonce: &[u8],
        collection: &str,
    ) -> v1::DeviceReadProof {
        let interest = scope(collection);
        let (issued_at_ms, expires_at_ms) = (T0 as u64, T0 as u64 + 60_000);
        let message = canon::device_read_proof(&canon::DeviceReadProofFields {
            device_id: "phone",
            principal_id: "owner",
            destination_env_id: destination,
            method: METHOD,
            request_sha256: &REQ,
            subscription_id: None,
            interest_scope_digest: &interest,
            channel_binding_hash: &binding,
            read_nonce: nonce,
            issued_at_ms,
            expires_at_ms,
        });
        v1::DeviceReadProof {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            destination_env_id: destination.into(),
            subscription_id: None,
            interest_scope_digest: interest.to_vec(),
            channel_binding_hash: binding.to_vec(),
            read_nonce: nonce.to_vec(),
            issued_at: canon::timestamp_from_ms(issued_at_ms).ok(),
            expires_at: canon::timestamp_from_ms(expires_at_ms).ok(),
            device_ed25519_sig: canon::sign(&device_key(), &message).to_vec(),
            method: METHOD.into(),
            request_sha256: REQ.to_vec(),
        }
    }

    fn tls(exporter: u8) -> ConnCtx {
        ConnCtx {
            locality: super::super::Locality::Remote,
            transport: Transport::Tls,
            binding: ChannelBinding::TlsExporter([exporter; 32]),
            mesh_peer: None,
            device_static: None,
        }
    }

    fn h_cg_tls(exporter: u8) -> [u8; 32] {
        canon::h_cg(GatewayBinding::TlsExporter(&[exporter; 32]))
    }

    fn relay() -> ConnCtx {
        ConnCtx {
            transport: Transport::MeshNoise,
            binding: ChannelBinding::Noise([6; 32]),
            mesh_peer: Some(MeshPeer {
                env_id: "gw".into(),
                noise_static: GW_NOISE,
            }),
            ..tls(0)
        }
    }

    fn direct(handshake: u8) -> ConnCtx {
        ConnCtx {
            transport: Transport::CoordNoise,
            binding: ChannelBinding::Noise([handshake; 32]),
            device_static: Some(DEVICE_X25519),
            ..tls(0)
        }
    }

    fn h_cd_noise(handshake: u8) -> [u8; 32] {
        canon::h_cd(DestinationBinding::NoiseHandshake(&[handshake; 32]))
    }

    fn actor() -> Actor {
        Actor::device("owner", "phone")
    }

    async fn gateway(
        daemon: &Arc<AkortDaemon>,
        ctx: &ConnCtx,
        gateway_read_proof: Option<&v1::DeviceReadProof>,
        read_proof: Option<&v1::DeviceReadProof>,
    ) -> Result<GatewayRead, Status> {
        let scope_a = scope("a");
        let request = GatewayReadRequest {
            gateway_read_proof,
            read_proof,
            read: read(&scope_a),
            live_tail: false,
        };
        authorize_gateway_read(daemon, ctx, &actor(), request).await
    }

    fn upstream_proof(nonce: u8) -> v1::DeviceReadProof {
        let nonce = [nonce; 32];
        proof(
            "dest",
            canon::h_cd(DestinationBinding::DestChallenge(&nonce)),
            &nonce,
            "a",
        )
    }

    async fn gateway_daemon(dir: &TempDir, clock: &Arc<FakeBootClock>) -> Arc<AkortDaemon> {
        open(
            dir,
            "gw",
            clock,
            pin("dest", dest_key().verifying_key().to_bytes(), [7; 32]),
        )
        .await
    }

    fn authorized(collection: &str) -> ReadAuthorized {
        ReadAuthorized {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            destination_env_id: "dest".into(),
            interest_scope_digest: scope(collection),
            expires_at_ms: T0 as u64 + 60_000,
            authz_epoch: 0,
        }
    }

    async fn cache_row(daemon: &Arc<AkortDaemon>, grant: v1::CacheReadGrant) {
        daemon
            .host(move |tx| {
                let expires = canon::timestamp_ms(grant.grant_expires_at.as_ref().expect("expiry")).expect("ms");
                tx.sql()
                    .execute(
                        "INSERT INTO peer_snapshot_cache VALUES ('dest', ?1, ?2, ?3, 'Thread', 't1', 'e', 1, ?4, ?5, ?6, x'')",
                        params![
                            grant.device_id,
                            grant.principal_id,
                            grant.interest_scope,
                            expires as i64,
                            grant.grant_envelope_blob,
                            grant.grant_signature
                        ],
                    )
                    .expect("insert cache row");
                Ok(())
            })
            .await
            .expect("host")
            .expect("cache row");
    }

    #[tokio::test]
    async fn h_cg_is_valid_only_on_its_own_connection() {
        let dir = TempDir::new();
        let clock = Arc::new(FakeBootClock::new(T0));
        let daemon = gateway_daemon(&dir, &clock).await;
        let upstream = upstream_proof(1);

        let foreign = proof("dest", h_cg_tls(1), &[10; 16], "a");
        let err = gateway(&daemon, &tls(2), Some(&foreign), Some(&upstream))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        let unbound = ConnCtx {
            binding: ChannelBinding::Unbound,
            ..tls(1)
        };
        assert!(
            gateway(&daemon, &unbound, Some(&foreign), Some(&upstream))
                .await
                .is_err()
        );

        let read = gateway(&daemon, &tls(1), Some(&foreign), Some(&upstream))
            .await
            .expect("own connection");
        assert!(matches!(read, GatewayRead::Upstream { .. }));
    }

    #[tokio::test]
    async fn cache_miss_needs_both_proofs_and_refusals_burn_nothing() {
        let dir = TempDir::new();
        let clock = Arc::new(FakeBootClock::new(T0));
        let daemon = gateway_daemon(&dir, &clock).await;
        let gw = proof("dest", h_cg_tls(1), &[11; 16], "a");
        let upstream = upstream_proof(2);

        let err = gateway(&daemon, &tls(1), None, Some(&upstream))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        let err = gateway(&daemon, &tls(1), Some(&gw), None)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        let gw_as_upstream = gateway(&daemon, &tls(1), Some(&gw), Some(&gw))
            .await
            .unwrap_err();
        assert_eq!(gw_as_upstream.code(), tonic::Code::PermissionDenied);

        gateway(&daemon, &tls(1), Some(&gw), Some(&upstream))
            .await
            .expect("nonce survived the refusals");
        let replay = gateway(&daemon, &tls(1), Some(&gw), Some(&upstream))
            .await
            .unwrap_err();
        assert_eq!(replay.message(), "read nonce already used");
    }

    #[tokio::test]
    async fn cached_grant_hits_carries_authz_epoch_evicts_and_is_reverified_after_restart() {
        let dir = TempDir::new();
        let clock = Arc::new(FakeBootClock::new(T0));
        let daemon = gateway_daemon(&dir, &clock).await;
        let grant =
            sign_cache_read_grant(&dest_key(), &authorized("a"), 3, T0 as u64).expect("sign");
        let verified = verify_upstream_grant(&daemon, &authorized("a"), &grant)
            .await
            .expect("upstream grant");
        assert_eq!((verified.owner_epoch, verified.authz_epoch), (3, 0));
        let mut forged = grant.clone();
        forged.owner_epoch = 4;
        assert!(
            verify_upstream_grant(&daemon, &authorized("a"), &forged)
                .await
                .is_err()
        );
        cache_row(&daemon, grant.clone()).await;

        let gw = proof("dest", h_cg_tls(1), &[20; 16], "a");
        let GatewayRead::Hit { grant: hit, .. } = gateway(&daemon, &tls(1), Some(&gw), None)
            .await
            .expect("hit")
        else {
            panic!("expected a cache hit");
        };
        assert!(hit.is_current(daemon.mesh(), T0 as u64));
        daemon.mesh().bump_authz_epoch("phone");
        assert!(!hit.is_current(daemon.mesh(), T0 as u64));
        assert!(!hit.is_current(daemon.mesh(), hit.grant_expires_at_ms));

        daemon.shutdown();
        drop(daemon);
        let daemon = gateway_daemon(&dir, &clock).await;
        let gw = proof("dest", h_cg_tls(1), &[21; 16], "a");
        let after_restart = gateway(&daemon, &tls(1), Some(&gw), None)
            .await
            .expect("re-verified hit");
        assert!(matches!(after_restart, GatewayRead::Hit { .. }));
        let other_interest = proof("dest", h_cg_tls(1), &[22; 16], "b");
        assert!(
            gateway(&daemon, &tls(1), Some(&other_interest), None)
                .await
                .is_err()
        );

        daemon
            .host(|tx| {
                tx.sql()
                    .execute(
                        "UPDATE peer_snapshot_cache SET grant_signature = zeroblob(64)",
                        [],
                    )
                    .expect("tamper");
                Ok(())
            })
            .await
            .expect("host")
            .expect("tamper");
        let gw = proof("dest", h_cg_tls(1), &[23; 16], "a");
        let read = gateway(&daemon, &tls(1), Some(&gw), Some(&upstream_proof(3)))
            .await
            .expect("tampered row is a miss");
        assert!(matches!(read, GatewayRead::Upstream { .. }));

        cache_row(&daemon, grant).await;
        let evicted = daemon
            .host(|tx| Ok(evict_device(tx.sql(), "phone").expect("evict")))
            .await
            .expect("host")
            .expect("evict");
        assert_eq!(evicted, 1);
        let gw = proof("dest", h_cg_tls(1), &[24; 16], "a");
        assert!(gateway(&daemon, &tls(1), Some(&gw), None).await.is_err());
    }

    #[tokio::test]
    async fn h_cd_challenge_works_exactly_once() {
        let dir = TempDir::new();
        let clock = Arc::new(FakeBootClock::new(T0));
        let daemon = open(&dir, "dest", &clock, pin("gw", [8; 32], GW_NOISE)).await;
        let request = v1::IssueReadChallengeRequest {
            device_id: "phone".into(),
            destination_env_id: "dest".into(),
        };
        assert!(
            issue_read_challenge(&daemon, &tls(1), request.clone())
                .await
                .is_err()
        );
        let challenge = issue_read_challenge(&daemon, &relay(), request)
            .await
            .expect("challenge")
            .challenge
            .expect("challenge body");

        let nonce = challenge.nonce;
        let bound = proof(
            "dest",
            canon::h_cd(DestinationBinding::DestChallenge(&nonce)),
            &nonce,
            "a",
        );
        let authorized = verify_read_proof(&daemon, &relay(), &actor(), &bound, read(&scope("a")))
            .await
            .expect("first use");
        assert!(authorized.is_current(daemon.mesh()));
        let err = verify_read_proof(&daemon, &relay(), &actor(), &bound, read(&scope("a")))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "read challenge is unknown, used or expired");
        assert!(
            verify_read_proof(&daemon, &direct(1), &actor(), &bound, read(&scope("a")))
                .await
                .is_err()
        );

        let unissued = upstream_proof(9);
        assert!(
            verify_read_proof(&daemon, &relay(), &actor(), &unissued, read(&scope("a")))
                .await
                .is_err()
        );
        let gateway_bound = proof("dest", h_cg_tls(1), &[30; 16], "a");
        assert!(
            verify_read_proof(
                &daemon,
                &relay(),
                &actor(),
                &gateway_bound,
                read(&scope("a"))
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn read_nonce_seen_rejects_reuse_across_connections_and_interests() {
        let dir = TempDir::new();
        let clock = Arc::new(FakeBootClock::new(T0));
        let daemon = open(&dir, "dest", &clock, pin("gw", [8; 32], GW_NOISE)).await;
        let nonce = [40; 16];

        let first = proof("dest", h_cd_noise(1), &nonce, "a");
        verify_read_proof(&daemon, &direct(1), &actor(), &first, read(&scope("a")))
            .await
            .expect("first use");
        let other_interest = proof("dest", h_cd_noise(1), &nonce, "b");
        let err = verify_read_proof(
            &daemon,
            &direct(1),
            &actor(),
            &other_interest,
            read(&scope("b")),
        )
        .await
        .unwrap_err();
        assert_eq!(err.message(), "read nonce already used");
        let other_connection = proof("dest", h_cd_noise(2), &nonce, "a");
        let err = verify_read_proof(
            &daemon,
            &direct(2),
            &actor(),
            &other_connection,
            read(&scope("a")),
        )
        .await
        .unwrap_err();
        assert_eq!(err.message(), "read nonce already used");
        let mismatched = proof("dest", h_cd_noise(1), &[41; 16], "a");
        assert!(
            verify_read_proof(
                &daemon,
                &direct(2),
                &actor(),
                &mismatched,
                read(&scope("a"))
            )
            .await
            .is_err()
        );

        let fresh = proof("dest", h_cd_noise(2), &[42; 16], "a");
        verify_read_proof(&daemon, &direct(2), &actor(), &fresh, read(&scope("a")))
            .await
            .expect("fresh nonce");
        let scope_a = scope("a");
        let logs = ReadRequest {
            scope: Scope::Logs,
            ..read(&scope_a)
        };
        let unscoped = proof("dest", h_cd_noise(2), &[43; 16], "a");
        assert!(
            verify_read_proof(&daemon, &direct(2), &actor(), &unscoped, logs)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn sweep_is_indexed_and_bounded_per_tick() {
        let dir = TempDir::new();
        let clock = Arc::new(FakeBootClock::new(T0));
        let daemon = open(&dir, "dest", &clock, pin("gw", [8; 32], GW_NOISE)).await;
        let plan = daemon
            .host(|tx| {
                let sql = tx.sql();
                for i in 0..1_500u32 {
                    sql.execute(
                        "INSERT INTO read_nonce_seen VALUES ('phone', ?1, x'', x'', ?2)",
                        params![i.to_be_bytes().as_slice(), T0 - 1],
                    )
                    .expect("nonce row");
                }
                sql.execute(
                    "INSERT INTO read_nonce_seen VALUES ('phone', x'ff', x'', x'', ?1)",
                    params![T0 + 1],
                )
                .expect("live row");
                let mut stmt = sql
                    .prepare("EXPLAIN QUERY PLAN SELECT rowid FROM read_challenges WHERE expires_at <= 1 ORDER BY expires_at LIMIT 1000")
                    .expect("plan");
                let plan = stmt
                    .query_map([], |row| row.get::<_, String>(3))
                    .expect("plan rows")
                    .collect::<Result<Vec<_>, _>>()
                    .expect("plan");
                Ok(plan.join(" "))
            })
            .await
            .expect("host")
            .expect("seed");
        assert!(plan.contains("read_challenges_expires_idx"), "{plan}");

        assert_eq!(
            sweep_expired(&daemon).await.expect("tick"),
            SWEEP_LIMIT as usize
        );
        assert_eq!(sweep_expired(&daemon).await.expect("tick"), 500);
        assert_eq!(sweep_expired(&daemon).await.expect("tick"), 0);
    }

    #[tokio::test]
    async fn a_proof_for_another_scope_is_refused_before_its_nonce_is_used() {
        let dir = TempDir::new();
        let clock = Arc::new(FakeBootClock::new(T0));
        let daemon = open(&dir, "dest", &clock, pin("gw", [8; 32], GW_NOISE)).await;
        let narrow = proof("dest", h_cd_noise(1), &[50; 16], "a");
        let err = verify_read_proof(&daemon, &direct(1), &actor(), &narrow, read(&scope("b")))
            .await
            .unwrap_err();
        assert_eq!(
            err.message(),
            "read proof interest scope is not the subscribed scope"
        );
        verify_read_proof(&daemon, &direct(1), &actor(), &narrow, read(&scope("a")))
            .await
            .expect("the nonce survived the refusal");
    }

    #[test]
    fn subscribe_scope_binds_collection_filter_and_target_but_not_owner_epoch() {
        let base = v1::SubscribeRequest {
            interest_id: "i".into(),
            collection: "threads".into(),
            target: Some(v1::Target {
                environment_id: "env".into(),
                mission_id: Some("m".into()),
                owner_epoch: 1,
                ..Default::default()
            }),
            ..Default::default()
        };
        let digest = subscribe_request_scope_digest(&base);
        let mut epoch = base.clone();
        epoch.target.as_mut().expect("target").owner_epoch = 9;
        epoch.interest_id = "j".into();
        epoch.after_cursor = Some(4);
        assert_eq!(subscribe_request_scope_digest(&epoch), digest);
        let widened: [fn(&mut v1::SubscribeRequest); 5] = [
            |r| r.collection = "missions".into(),
            |r| r.filter = "x".into(),
            |r| r.target.as_mut().expect("target").mission_id = None,
            |r| r.target.as_mut().expect("target").environment_id = "other".into(),
            |r| r.target = None,
        ];
        for widen in widened {
            let mut wide = base.clone();
            widen(&mut wide);
            assert_ne!(subscribe_request_scope_digest(&wide), digest);
        }
    }

    #[test]
    fn remote_command_logs_scope_binds_env_and_command_only() {
        let base = v1::RemoteCommandLogRequest {
            command_id: "c1".into(),
            owner_epoch: 1,
            dispatch_fence: 1,
            after_ordinal: 0,
            read_proof: None,
        };
        let digest = remote_command_logs_scope_digest("env", &base);
        let cursor = v1::RemoteCommandLogRequest {
            owner_epoch: 2,
            dispatch_fence: 3,
            after_ordinal: 7,
            ..base.clone()
        };
        assert_eq!(remote_command_logs_scope_digest("env", &cursor), digest);
        let other = v1::RemoteCommandLogRequest {
            command_id: "c2".into(),
            ..base.clone()
        };
        assert_ne!(remote_command_logs_scope_digest("env", &other), digest);
        assert_ne!(remote_command_logs_scope_digest("other", &base), digest);
    }

    #[test]
    fn receipt_scope_binds_env_device_and_request_id() {
        let base = v1::ReceiptQuery {
            environment_id: "env".into(),
            device_id: "phone".into(),
            client_request_id: "r1".into(),
        };
        let digest = receipt_scope_digest(&base);
        for changed in [
            v1::ReceiptQuery {
                environment_id: "other".into(),
                ..base.clone()
            },
            v1::ReceiptQuery {
                device_id: "tablet".into(),
                ..base.clone()
            },
            v1::ReceiptQuery {
                client_request_id: "r2".into(),
                ..base.clone()
            },
        ] {
            assert_ne!(receipt_scope_digest(&changed), digest);
        }
    }

    #[tokio::test]
    async fn a_direct_tls_device_proves_over_its_own_exporter_only() {
        let dir = TempDir::new();
        let clock = Arc::new(FakeBootClock::new(T0));
        let daemon = open(&dir, "dest", &clock, pin("gw", [8; 32], GW_NOISE)).await;
        let own = proof("dest", h_cg_tls(1), &[60; 16], "a");
        verify_read_proof(&daemon, &tls(1), &actor(), &own, read(&scope("a")))
            .await
            .expect("the device on its own TLS connection");

        let moved = proof("dest", h_cg_tls(1), &[61; 16], "a");
        let err = verify_read_proof(&daemon, &tls(2), &actor(), &moved, read(&scope("a")))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");
        let borrowed = proof("dest", h_cg_tls(3), &[62; 16], "a");
        for caller in [
            Actor::device("owner", "tablet"),
            Actor::owner_with("owner", "phone"),
        ] {
            let err = verify_read_proof(&daemon, &tls(3), &caller, &borrowed, read(&scope("a")))
                .await
                .unwrap_err();
            assert_eq!(err.code(), tonic::Code::PermissionDenied, "{caller:?}");
        }
        verify_read_proof(&daemon, &tls(3), &actor(), &borrowed, read(&scope("a")))
            .await
            .expect("refusals consumed nothing");
        let err = verify_read_proof(&daemon, &tls(3), &actor(), &borrowed, read(&scope("a")))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "read nonce already used");
    }
}
