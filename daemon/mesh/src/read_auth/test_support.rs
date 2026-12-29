//! A gateway or destination that knows one device, for every crate that tests a proved read.

use super::*;
use crate::clock::FakeBootClock;
use crate::test_host::{CoreConfig, TestHost};
use crate::test_support::TempDir;
use crate::{DeviceGrant, PeerPin, ScopeSet, insert_device_key, pin_peer};

pub const T0: i64 = 1_800_000_000_000;

pub const METHOD: &str = "/akort.v1.EventStreamService/SyncEvents";

pub const REQ: [u8; 32] = [42; 32];

pub const DEVICE_X25519: [u8; 32] = [9; 32];

pub fn device_key() -> SigningKey {
    SigningKey::from_bytes(&[3; 32])
}

pub fn dest_key() -> SigningKey {
    SigningKey::from_bytes(&[4; 32])
}

pub fn scope(collection: &str) -> [u8; 32] {
    canon::subscribe_scope_digest(&canon::SubscribeScope {
        collection,
        environment_id: "dest",
        ..Default::default()
    })
}

pub fn read(scope_digest: &[u8; 32]) -> ReadRequest<'_> {
    ReadRequest {
        method: METHOD,
        request_sha256: &REQ,
        scope: Scope::Read,
        scope_digest,
    }
}

pub fn pin(env_id: &str, ed25519_pub: [u8; 32], noise: [u8; 32]) -> PeerPin {
    PeerPin {
        env_id: env_id.into(),
        ed25519_pub,
        noise_x25519_pub: noise,
        sealing_x25519_pub: [0; 32],
        revoked: false,
    }
}

/// A daemon serving `env` that knows the device and pins `peer`.
pub async fn open_on(
    host: &TestHost,
    dir: &TempDir,
    env: &str,
    clock: &Arc<FakeBootClock>,
    peer: PeerPin,
) -> Arc<DaemonCore> {
    let daemon = host.open(
        CoreConfig::new(&dir.0)
            .with_environment(env, env)
            .with_mesh_clock(clock.clone()),
    );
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

pub fn proof(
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

pub fn tls(exporter: u8) -> ConnCtx {
    ConnCtx {
        locality: crate::Locality::Remote,
        transport: Transport::Tls,
        binding: ChannelBinding::TlsExporter([exporter; 32]),
        mesh_peer: None,
        device_static: None,
    }
}

pub fn h_cg_tls(exporter: u8) -> [u8; 32] {
    canon::h_cg(GatewayBinding::TlsExporter(&[exporter; 32]))
}

pub fn actor() -> Actor {
    Actor::device("owner", "phone")
}

pub async fn gateway(
    daemon: &Arc<DaemonCore>,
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

pub fn upstream_proof(nonce: u8) -> v1::DeviceReadProof {
    let nonce = [nonce; 32];
    proof(
        "dest",
        canon::h_cd(DestinationBinding::DestChallenge(&nonce)),
        &nonce,
        "a",
    )
}

pub async fn gateway_daemon_on(
    host: &TestHost,
    dir: &TempDir,
    clock: &Arc<FakeBootClock>,
) -> Arc<DaemonCore> {
    open_on(
        host,
        dir,
        "gw",
        clock,
        pin("dest", dest_key().verifying_key().to_bytes(), [7; 32]),
    )
    .await
}

pub fn authorized(collection: &str) -> ReadAuthorized {
    ReadAuthorized {
        device_id: "phone".into(),
        principal_id: "owner".into(),
        destination_env_id: "dest".into(),
        interest_scope_digest: scope(collection),
        expires_at_ms: T0 as u64 + 60_000,
        authz_epoch: 0,
    }
}

pub async fn cache_row(daemon: &Arc<DaemonCore>, grant: v1::CacheReadGrant) {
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
