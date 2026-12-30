//! Remote route, pairing channel, and read-proof tests.

use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::client::{RouteHop, RouteKind};
use crate::identity::{ChannelBinding, DeviceKeys};
use crate::sync::{Collection, InterestSpec, InterestTable};
use crate::test_support::verify_proof;

fn interest(id: &str, env: &str) -> InterestSpec {
    InterestSpec {
        interest_id: id.into(),
        collection: Collection::Missions,
        target: v1::Target {
            environment_id: env.into(),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 0,
    }
}

fn subscribe_of(frame: &v1::ClientFrame) -> &v1::SubscribeRequest {
    match frame.frame.as_ref() {
        Some(ClientFrameKind::Subscribe(request)) => request,
        other => panic!("expected a subscribe, got {other:?}"),
    }
}

/// A destination that numbers its challenges so every proof can be traced to its own.
fn counting_issuer(calls: Arc<AtomicU64>) -> ChallengeIssuer {
    Arc::new(move |request: v1::IssueReadChallengeRequest| {
        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            Ok(v1::IssueReadChallengeResponse {
                challenge: Some(v1::ReadChallenge {
                    nonce: vec![n as u8; 32],
                    device_id: request.device_id,
                    destination_env_id: request.destination_env_id,
                    expires_at: canon::timestamp_from_ms(now_ms() + 120_000).ok(),
                }),
            })
        })
    })
}

use akort_mesh::canon;

#[tokio::test]
async fn every_remote_subscribe_and_resubscribe_is_proved_against_the_current_binding() {
    let keys = Arc::new(DeviceKeys::generate().unwrap());
    let signer = DeviceSigner::new(keys.clone(), "phone", "owner", "env-gateway");
    let link = MeshLink::default();
    link.set(ChannelBinding::TlsExporter([1; 32]), None);
    let calls = Arc::new(AtomicU64::new(0));
    let (tx, rx) = mpsc::channel(16);
    let (mut out, mut errors) = prove_outbound(
        signer,
        Some(link.clone()),
        None,
        counting_issuer(calls.clone()),
        ReceiverStream::new(rx),
    );

    let mut table = InterestTable::new("env-gateway");
    let remote = table.subscribe(interest("peer", "env-peer"));
    let local = table.subscribe(interest("home", ""));
    for frame in [remote, local] {
        tx.send(frame).await.unwrap();
    }
    let first = out.next().await.unwrap();
    let first = subscribe_of(&first).clone();
    let home = out.next().await.unwrap();
    let home_proof = subscribe_of(&home).read_proof.as_ref().unwrap();
    assert!(verify_proof(home_proof, &keys));
    assert_eq!(home_proof.destination_env_id, "env-gateway");
    assert_eq!(
        home_proof.channel_binding_hash,
        ChannelBinding::TlsExporter([1; 32]).gateway_hash(),
        "a home subscribe proves over its own direct TLS exporter"
    );
    assert!(subscribe_of(&home).gateway_read_proof.is_none());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a home subscribe needs no challenge"
    );
    let (dest, gateway) = (
        first.read_proof.as_ref().unwrap(),
        first.gateway_read_proof.as_ref().unwrap(),
    );
    assert!(verify_proof(dest, &keys) && verify_proof(gateway, &keys));
    assert_eq!(
        gateway.channel_binding_hash,
        ChannelBinding::TlsExporter([1; 32]).gateway_hash()
    );

    // A reconnect replaces the binding; the resubscribes must carry new proofs for it.
    link.set(ChannelBinding::TlsExporter([2; 32]), None);
    for frame in table.reconnect() {
        tx.send(frame).await.unwrap();
    }
    let mut resubscribed = Vec::new();
    for _ in 0..2 {
        let frame = out.next().await.unwrap();
        resubscribed.push(subscribe_of(&frame).clone());
    }
    let again = resubscribed
        .iter()
        .find(|r| r.interest_id == "peer")
        .unwrap();
    let (dest2, gateway2) = (
        again.read_proof.as_ref().unwrap(),
        again.gateway_read_proof.as_ref().unwrap(),
    );
    assert!(verify_proof(dest2, &keys) && verify_proof(gateway2, &keys));
    assert_eq!(
        gateway2.channel_binding_hash,
        ChannelBinding::TlsExporter([2; 32]).gateway_hash()
    );
    assert_ne!(gateway2.channel_binding_hash, gateway.channel_binding_hash);
    assert_ne!(dest2.read_nonce, dest.read_nonce);
    assert_eq!(
        gateway2.request_sha256,
        crate::subscribe_request_digest(again)
    );
    let home_again = resubscribed
        .iter()
        .find(|r| r.interest_id == "home")
        .unwrap();
    let home_again_proof = home_again.read_proof.as_ref().unwrap();
    assert!(verify_proof(home_again_proof, &keys));
    assert_eq!(
        home_again_proof.channel_binding_hash,
        ChannelBinding::TlsExporter([2; 32]).gateway_hash()
    );
    assert_ne!(home_again_proof.read_nonce, home_proof.read_nonce);
    assert!(home_again.gateway_read_proof.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    drop(tx);
    assert!(out.next().await.is_none());
    assert!(errors.next().await.is_none());
}

#[tokio::test]
async fn failing_to_prove_surfaces_an_error_and_sends_nothing() {
    let keys = Arc::new(DeviceKeys::generate().unwrap());
    let signer = DeviceSigner::new(keys, "phone", "owner", "env-gateway");
    let unavailable: ChallengeIssuer =
        Arc::new(|_| Box::pin(async { Err(ClientError::Transport("relay down".into())) }));
    let bound = MeshLink::default();
    bound.set(ChannelBinding::TlsExporter([1; 32]), None);
    for (link, issuer) in [
        (Some(bound), unavailable),
        (None, counting_issuer(Arc::default())),
        (Some(MeshLink::default()), counting_issuer(Arc::default())),
    ] {
        let (tx, rx) = mpsc::channel(4);
        let (mut out, mut errors) =
            prove_outbound(signer.clone(), link, None, issuer, ReceiverStream::new(rx));
        let mut table = InterestTable::new("env-gateway");
        tx.send(table.subscribe(interest("peer", "env-peer")))
            .await
            .unwrap();
        assert!(matches!(errors.next().await, Some(Err(_))));
        assert!(out.next().await.is_none(), "an unproved subscribe was sent");
    }
}

#[tokio::test]
async fn route_order_is_stored_verbatim_and_replaced_per_environment() {
    let transport = GrpcTransport::lazy("grpc://127.0.0.1:1").unwrap();
    let hop = |kind, endpoint: &str| RouteHop {
        kind,
        endpoint: endpoint.into(),
    };
    let route = RemoteRoute {
        env_id: "env-peer".into(),
        hops: vec![
            hop(RouteKind::Coord, "wss://relay/v1/tunnel"),
            hop(RouteKind::DirectTls, "peer:7443"),
            hop(RouteKind::MeshNoise, "peer:7444"),
        ],
    };
    transport.set_remote_route(route.clone()).await.unwrap();
    assert_eq!(transport.remote_route("env-peer"), Some(route));
    let narrowed = RemoteRoute {
        env_id: "env-peer".into(),
        hops: vec![hop(RouteKind::DirectTls, "peer:7443")],
    };
    transport.set_remote_route(narrowed.clone()).await.unwrap();
    assert_eq!(transport.remote_route("env-peer"), Some(narrowed.clone()));
    assert_eq!(transport.remote_route("env-other"), None);

    for bad in [
        RemoteRoute {
            env_id: String::new(),
            hops: narrowed.hops.clone(),
        },
        RemoteRoute {
            env_id: "env-peer".into(),
            hops: Vec::new(),
        },
        RemoteRoute {
            env_id: "env-peer".into(),
            hops: vec![hop(RouteKind::DirectTls, " ")],
        },
        RemoteRoute {
            env_id: "env-peer".into(),
            hops: vec![
                hop(RouteKind::DirectTls, "peer:1"),
                hop(RouteKind::DirectTls, "peer:1"),
            ],
        },
    ] {
        assert!(matches!(
            transport.set_remote_route(bad).await,
            Err(ClientError::InvalidArgument(_))
        ));
    }
    assert_eq!(transport.remote_route("env-peer"), Some(narrowed));
}

#[tokio::test]
async fn pairing_needs_its_own_channel_and_that_channel_serves_nothing_else() {
    let transport = GrpcTransport::lazy("grpc://127.0.0.1:1").unwrap();
    assert!(matches!(
        transport
            .pair_with_offer(PairingInput::TypedCode {
                address: "127.0.0.1:1".into(),
                code: "00000000-0000000000".into(),
            })
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    let mut pairing = transport.clone();
    pairing.pairing_only = true;
    let refused = |result: Result<(), ClientError>| {
        assert!(
            matches!(&result, Err(ClientError::InvalidArgument(m)) if m.contains("pairing channel")),
            "{result:?}"
        );
    };
    refused(pairing.list_missions(Default::default()).await.map(drop));
    refused(pairing.get_host_pins(Default::default()).await.map(drop));
    refused(
        pairing
            .create_pairing_offer(Default::default())
            .await
            .map(drop),
    );
    refused(
        pairing
            .issue_read_challenge(Default::default())
            .await
            .map(drop),
    );
    let (_tx, rx) = mpsc::channel(1);
    refused(pairing.sync_events(ReceiverStream::new(rx)).await.map(drop));
}

#[tokio::test]
async fn host_pins_on_an_unpinned_channel_fail_closed_without_a_request() {
    let transport = GrpcTransport::lazy("grpc://127.0.0.1:1").unwrap();
    assert!(matches!(
        transport.get_host_pins(Default::default()).await,
        Err(ClientError::InvalidArgument(_))
    ));
}

#[tokio::test]
async fn a_mode_2_only_qr_is_not_dialed_over_direct_tls() {
    let device = DeviceSigner::new(
        Arc::new(DeviceKeys::generate().unwrap()),
        "phone",
        "owner",
        "env",
    );
    let qr = |spki: [u8; 32], locator: Option<&str>| {
        PairingInput::Qr(v1::PairingQr {
            offer_id: "offer".into(),
            origin_env_id: "env".into(),
            origin_ed25519_pub: vec![1; 32],
            origin_noise_x25519_pub: vec![2; 32],
            origin_sealing_x25519_pub: vec![3; 32],
            tls_spki_sha256: spki.to_vec(),
            coordination_url: locator.map(|_| "wss://relay.example".into()),
            origin_node_pub: locator.map(|_| vec![4; 32]),
            secret: vec![5; 32],
            locator: locator.map(str::to_owned),
        })
    };
    let input = qr([9; 32], Some("ABCDEFGH"));
    let PairingInput::Qr(hybrid) = &input else {
        unreachable!()
    };
    let hybrid = hybrid.clone();
    let partial = PairingInput::Qr(v1::PairingQr {
        locator: None,
        ..hybrid
    });
    for input in [qr([0; 32], Some("ABCDEFGH")), partial] {
        let outcome =
            GrpcTransport::pairing_channel("127.0.0.1:1", &input, device.clone()).await;
        assert!(matches!(outcome, Err(ClientError::InvalidArgument(_))));
    }
}

#[test]
fn typed_pairing_must_dial_the_address_it_was_given() {
    let input = PairingInput::TypedCode {
        address: "a.example:7443".into(),
        code: "00000000-0000000000".into(),
    };
    let keys = Arc::new(DeviceKeys::generate().unwrap());
    let device = DeviceSigner::new(keys, "phone", "owner", "env");
    let outcome = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(GrpcTransport::pairing_channel(
            "b.example:7443",
            &input,
            device,
        ));
    assert!(matches!(outcome, Err(ClientError::InvalidArgument(_))));
}

/// P1-1: every public plaintext constructor is loopback-only and never carries TLS.
#[tokio::test]
async fn plaintext_constructors_refuse_tls_schemes_and_remote_hosts() {
    for endpoint in [
        "grpc://10.0.0.5:50051",
        "http://akort.example:50051",
        "grpcs://127.0.0.1:7443",
        "https://127.0.0.1:7443",
    ] {
        assert!(
            matches!(
                GrpcTransport::lazy(endpoint),
                Err(ClientError::InvalidArgument(_))
            ),
            "lazy {endpoint}"
        );
        assert!(
            matches!(
                GrpcTransport::connect(endpoint).await,
                Err(ClientError::InvalidArgument(_))
            ),
            "connect {endpoint}"
        );
    }
    assert!(http_uri("grpcs://127.0.0.1:1").is_err());
    assert!(GrpcTransport::lazy("grpc://127.0.0.1:50051").is_ok());
    assert!(GrpcTransport::lazy("http://[::1]:50051").is_ok());
}

/// P1-2: the home host's direct rule (`read_auth::verify_read_proof`): `h_cg(TlsExporter)` on direct
/// TLS, `h_cd(Noise h)` over Mode 2, destination = this host, no gateway proof, a fresh nonce each time.
#[test]
fn home_subscribe_proof_follows_the_hosts_direct_binding_rule() {
    let keys = Arc::new(DeviceKeys::generate().unwrap());
    let signer = DeviceSigner::new(keys.clone(), "phone", "owner", "env-home");
    let mut table = InterestTable::new("env-home");
    let frame = table.subscribe(interest("home", ""));
    let base = subscribe_of(&frame).clone();
    for (binding, expected) in [
        (
            ChannelBinding::TlsExporter([3; 32]),
            akort_mesh::canon::h_cg(akort_mesh::canon::GatewayBinding::TlsExporter(
                &[3; 32],
            )),
        ),
        (
            ChannelBinding::Noise([4; 32]),
            akort_mesh::canon::h_cd(akort_mesh::canon::DestinationBinding::NoiseHandshake(
                &[4; 32],
            )),
        ),
    ] {
        let mut request = base.clone();
        signer
            .prove_home_subscribe(&mut request, binding, now_ms())
            .unwrap();
        let proof = request.read_proof.as_ref().unwrap();
        assert!(verify_proof(proof, &keys));
        assert_eq!(proof.channel_binding_hash, expected);
        assert_eq!(proof.destination_env_id, "env-home");
        assert_eq!(proof.subscription_id.as_deref(), Some("home"));
        assert_eq!(
            proof.interest_scope_digest,
            crate::subscribe_scope_digest(&request)
        );
        assert_eq!(
            proof.request_sha256,
            crate::subscribe_request_digest(&request)
        );
        assert!(request.gateway_read_proof.is_none());
    }
    let peer = table.subscribe(interest("peer", "env-peer"));
    let mut peer = subscribe_of(&peer).clone();
    assert!(
        signer
            .prove_home_subscribe(&mut peer, ChannelBinding::TlsExporter([3; 32]), now_ms())
            .is_err()
    );
}

/// P2d: neither the QR secret nor the typed code reaches a log line.
#[test]
fn pairing_input_debug_redacts_secrets() {
    let typed = PairingInput::TypedCode {
        address: "host:1".into(),
        code: "ABCDEFGH-JKMNPQRSTV".into(),
    };
    let qr = PairingInput::Qr(v1::PairingQr {
        offer_id: "offer-1".into(),
        secret: vec![0xAB; 32],
        ..Default::default()
    });
    let (typed, qr) = (format!("{typed:?}"), format!("{qr:?}"));
    assert!(
        !typed.contains("JKMNPQRSTV") && typed.contains("REDACTED"),
        "{typed}"
    );
    assert!(!qr.contains("171") && qr.contains("REDACTED"), "{qr}");
}
