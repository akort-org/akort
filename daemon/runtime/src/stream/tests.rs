mod plan;
mod proofs;

use std::time::Duration;

use akort_mesh::canon::DestinationBinding;
use ed25519_dalek::SigningKey;

use super::*;
use crate::daemon::DaemonConfig;
use crate::mesh::clock::FakeBootClock;
use crate::mesh::{
    ChannelBinding, DeviceGrant, Locality, PeerPin, ScopeSet, Transport, insert_device_key,
    pin_peer,
};

const T0: i64 = 1_800_000_000_000;
const DEVICE_X25519: [u8; 32] = [9; 32];

struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("akort-stream-{}", uuid::Uuid::now_v7()));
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

async fn open(dir: &TempDir, clock: &Arc<FakeBootClock>) -> Arc<AkortDaemon> {
    let daemon = crate::daemon::test_support::template::open(
        DaemonConfig::new(&dir.0)
            .with_environment("env-a", "env-a")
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
    let peer = PeerPin {
        env_id: "env-b".into(),
        ed25519_pub: [1; 32],
        noise_x25519_pub: [7; 32],
        sealing_x25519_pub: [0; 32],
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

fn phone() -> Actor {
    Actor::device("owner", "phone")
}

fn direct() -> ConnCtx {
    ConnCtx {
        locality: Locality::Remote,
        transport: Transport::CoordNoise,
        binding: ChannelBinding::Noise([4; 32]),
        mesh_peer: None,
        device_static: Some(DEVICE_X25519),
    }
}

fn subscribe(env: &str, generation: u64) -> v1::SubscribeRequest {
    v1::SubscribeRequest {
        interest_id: "i".into(),
        generation,
        target: Some(v1::Target {
            environment_id: env.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// `request` with a `read_proof` that expires `ttl_ms` after `T0`.
fn proved(request: v1::SubscribeRequest, nonce: u8, ttl_ms: u64) -> v1::SubscribeRequest {
    let (scope, subscription) = (
        subscribe_request_scope_digest(&request),
        request.interest_id.clone(),
    );
    proved_as(request, nonce, ttl_ms, scope, Some(&subscription))
}

/// Like `proved`, but signing an arbitrary scope and `subscription_id`.
fn proved_as(
    mut request: v1::SubscribeRequest,
    nonce: u8,
    ttl_ms: u64,
    interest: [u8; 32],
    subscription_id: Option<&str>,
) -> v1::SubscribeRequest {
    let sha256 = subscribe_sha256(&request);
    let binding = canon::h_cd(DestinationBinding::NoiseHandshake(&[4; 32]));
    let (issued_at_ms, expires_at_ms) = (T0 as u64, T0 as u64 + ttl_ms);
    let message = canon::device_read_proof(&canon::DeviceReadProofFields {
        device_id: "phone",
        principal_id: "owner",
        destination_env_id: "env-a",
        method: SYNC_EVENTS_METHOD,
        request_sha256: &sha256,
        subscription_id,
        interest_scope_digest: &interest,
        channel_binding_hash: &binding,
        read_nonce: &[nonce; 16],
        issued_at_ms,
        expires_at_ms,
    });
    request.read_proof = Some(v1::DeviceReadProof {
        device_id: "phone".into(),
        principal_id: "owner".into(),
        destination_env_id: "env-a".into(),
        subscription_id: subscription_id.map(str::to_owned),
        interest_scope_digest: interest.to_vec(),
        channel_binding_hash: binding.to_vec(),
        read_nonce: vec![nonce; 16],
        issued_at: canon::timestamp_from_ms(issued_at_ms).ok(),
        expires_at: canon::timestamp_from_ms(expires_at_ms).ok(),
        device_ed25519_sig: canon::sign(&device_key(), &message).to_vec(),
        method: SYNC_EVENTS_METHOD.into(),
        request_sha256: sha256.to_vec(),
    });
    request
}

type Inbound = mpsc::Sender<Result<v1::ClientFrame, Status>>;

fn open_stream(
    daemon: &Arc<AkortDaemon>,
    actor: Actor,
    ctx: ConnCtx,
    request: v1::SubscribeRequest,
) -> (Inbound, Outbound) {
    let (tx, rx) = mpsc::channel(4);
    let frames = sync_events(
        daemon.clone(),
        actor,
        ctx,
        tokio_stream::wrappers::ReceiverStream::new(rx),
    );
    tx.try_send(Ok(v1::ClientFrame {
        frame: Some(ClientFrame::Subscribe(request)),
    }))
    .expect("subscribe");
    (tx, frames)
}

async fn next(frames: &mut Outbound) -> Option<Result<v1::ServerFrame, Status>> {
    tokio::time::timeout(Duration::from_secs(10), frames.next())
        .await
        .expect("frame within deadline")
}

async fn first_error(frames: &mut Outbound) -> Status {
    loop {
        match next(frames).await.expect("stream open") {
            Ok(_) => {}
            Err(status) => return status,
        }
    }
}

fn authorized(daemon: &AkortDaemon, expires_at_ms: u64) -> ReadAuthorized {
    ReadAuthorized {
        device_id: "phone".into(),
        principal_id: "owner".into(),
        destination_env_id: "env-a".into(),
        interest_scope_digest: subscribe_request_scope_digest(&subscribe("env-a", 1)),
        expires_at_ms,
        authz_epoch: daemon.mesh().authz_epoch("phone"),
    }
}

fn ready() -> v1::ServerFrame {
    v1::ServerFrame {
        frame: Some(Frame::CaughtUp(v1::CaughtUpFrame::default())),
    }
}

fn queue(gate: &Arc<Gate>, rx: usize) -> (mpsc::Sender<Queued>, Outbound) {
    let (tx, frames) = mpsc::channel(8);
    for _ in 0..rx {
        tx.try_send(Queued {
            frame: Ok(ready()),
            gate: Some(gate.clone()),
        })
        .expect("queue");
    }
    (
        tx,
        Outbound {
            rx: frames,
            ended: false,
        },
    )
}

#[tokio::test]
async fn a_device_without_a_grant_cannot_stream_with_or_without_a_proof() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let ungranted = || Actor::device("owner", "tablet");
    let tls = || ConnCtx {
        transport: Transport::Tls,
        device_static: None,
        ..direct()
    };
    for (request, code) in [
        (subscribe("env-a", 1), tonic::Code::Unauthenticated),
        (
            proved(subscribe("env-a", 1), 1, 60_000),
            tonic::Code::PermissionDenied,
        ),
    ] {
        let (_tx, mut frames) = open_stream(&daemon, ungranted(), tls(), request);
        let refused = first_error(&mut frames).await;
        assert_eq!(refused.code(), code, "{refused:?}");
    }
}

#[tokio::test]
async fn every_ready_names_the_epoch_of_the_store() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let own = daemon.stream_epoch().to_owned();
    assert!(!own.is_empty());
    let head = daemon.head();
    let subscriptions = [
        (None, None),
        (Some(head), Some(own.clone())),
        (Some(head), Some("another".to_owned())),
        (Some(head + 1), Some(own.clone())),
    ];
    for (nonce, (after_cursor, stream_epoch)) in (1..).zip(subscriptions) {
        let case = format!("{after_cursor:?} {stream_epoch:?}");
        let request = v1::SubscribeRequest {
            after_cursor,
            stream_epoch,
            ..subscribe("env-a", 1)
        };
        let request = proved(request, nonce, 60_000);
        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request);
        let first = next(&mut frames).await.expect("stream open");
        let Some(Frame::Ready(ready)) = first.expect("admitted").frame else {
            panic!("{case}: Ready comes first");
        };
        assert_eq!(ready.stream_epoch, own, "{case}");
    }
}

#[tokio::test]
async fn bridge_actor_stream_is_refused_before_subscribing_or_delivering_events() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let (_tx, mut frames) = open_stream(
        &daemon,
        Actor::bridge("tok-1", "default"),
        direct(),
        subscribe("env-a", 1),
    );
    let denied = next(&mut frames)
        .await
        .expect("stream item")
        .expect_err("bridge denied");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    assert_eq!(denied.message(), "bridge credentials cannot stream events");
    assert!(next(&mut frames).await.is_none(), "no events are delivered");
}

#[tokio::test]
async fn a_downgrade_drops_every_queued_frame() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let gate = Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 60_000), None).expect("gate");
    let (_tx, mut frames) = queue(&gate, 3);

    assert!(next(&mut frames).await.expect("frame").is_ok());
    daemon.mesh().bump_authz_epoch("phone");
    let denied = next(&mut frames).await.expect("item").expect_err("denied");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    assert!(next(&mut frames).await.is_none(), "queued frames are gone");
}

fn lapsing(gate: &Arc<Gate>, clock: &Arc<FakeBootClock>) -> JoinHandle<Status> {
    let (gate, clock): (_, Arc<dyn BootClock>) = (gate.clone(), clock.clone());
    tokio::spawn(async move { gate.lapse(clock).await })
}

async fn settle() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn a_frame_queued_before_expiry_is_dropped_at_emission() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let gate = Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 150), None).expect("gate");
    let (_tx, mut frames) = queue(&gate, 2);
    let lapse = lapsing(&gate, &clock);

    clock.advance(Duration::from_millis(149));
    settle().await;
    assert!(!lapse.is_finished(), "the deadline has not fired yet");
    assert!(
        next(&mut frames).await.expect("frame").is_ok(),
        "still inside the proof's lifetime"
    );

    clock.advance(Duration::from_millis(1));
    let status = lapse.await.expect("lapse task");
    assert_eq!(status.message(), "read proof expired");
    let denied = next(&mut frames).await.expect("item").expect_err("expired");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    assert!(
        next(&mut frames).await.is_none(),
        "the queued frame is gone"
    );
}

#[tokio::test]
async fn the_earlier_of_the_gateway_and_destination_proofs_ends_the_stream() {
    for (gateway_ms, destination_ms) in [(60_000, 100), (100, 60_000), (100, 100)] {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;
        let verified = authorized(&daemon, T0 as u64 + gateway_ms);
        let gate = Gate::new(&daemon, &verified, Some(T0 as u64 + destination_ms)).expect("gate");
        let (_tx, mut frames) = queue(&gate, 1);
        let lapse = lapsing(&gate, &clock);

        clock.advance(Duration::from_millis(99));
        settle().await;
        assert!(!lapse.is_finished(), "{gateway_ms}/{destination_ms}");
        clock.advance(Duration::from_millis(1));
        let status = lapse.await.expect("lapse task");
        assert_eq!(status.message(), "read proof expired");
        let denied = next(&mut frames).await.expect("item").expect_err("expired");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert!(next(&mut frames).await.is_none());
    }
}

#[tokio::test]
async fn a_clock_step_past_the_expiry_ends_the_stream_and_a_step_back_re_arms_it() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let gate = Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 1_000), None).expect("gate");
    let (_tx, mut frames) = queue(&gate, 1);
    let lapse = lapsing(&gate, &clock);

    clock.set_realtime(T0 - 5_000);
    settle().await;
    assert!(!lapse.is_finished());
    assert!(next(&mut frames).await.expect("frame").is_ok());
    clock.set_realtime(T0 + 1_000);
    assert_eq!(
        lapse.await.expect("lapse task").message(),
        "read proof expired"
    );
    assert!(!gate.is_current());
}

/// An interest as `run` holds it, with its expiry task armed on the fake clock.
fn interest(gate: &Arc<Gate>, generation: u64, clock: &Arc<FakeBootClock>) -> Interest {
    let (guarded, clock): (_, Arc<dyn BootClock>) = (gate.clone(), clock.clone());
    Interest {
        generation,
        acked: 0,
        task: tokio::spawn(std::future::pending::<()>()),
        guard: Some(tokio::spawn(async move {
            let _ = guarded.lapse(clock).await;
        })),
        gate: Some(gate.clone()),
    }
}

fn marker() -> v1::ServerFrame {
    v1::ServerFrame {
        frame: Some(Frame::Ready(Default::default())),
    }
}

fn gated(gate: &Arc<Gate>) -> Queued {
    Queued {
        frame: Ok(ready()),
        gate: Some(gate.clone()),
    }
}

#[tokio::test]
async fn a_closed_interests_queued_frames_are_never_emitted_after_expiry() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let gate = Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 150), None).expect("gate");
    let (tx, mut frames) = queue(&gate, 2);
    let closed = interest(&gate, 1, &clock);

    closed.stop();
    clock.advance(Duration::from_millis(500));
    settle().await;
    tx.try_send(gated(&gate))
        .expect("a late frame of the dead interest");
    tx.try_send(Queued {
        frame: Ok(marker()),
        gate: None,
    })
    .expect("another interest's frame");

    let first = next(&mut frames)
        .await
        .expect("item")
        .expect("not an error");
    assert!(
        matches!(first.frame, Some(Frame::Ready(_))),
        "nothing of the closed interest is emitted, and the stream is not torn down"
    );
}

#[tokio::test]
async fn a_resubscribe_drops_the_old_generations_frames_and_gives_the_new_one_its_own_gate() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let old = Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 150), None).expect("gate");
    let new = Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 60_000), None).expect("gate");
    let (tx, mut frames) = queue(&old, 2);
    let replaced = interest(&old, 1, &clock);
    let current = interest(&new, 2, &clock);

    replaced.halt();
    tx.try_send(Queued {
        frame: Ok(marker()),
        gate: Some(new.clone()),
    })
    .expect("the new generation's frame");
    clock.advance(Duration::from_millis(500));
    settle().await;

    let first = next(&mut frames)
        .await
        .expect("item")
        .expect("not an error");
    assert!(
        matches!(first.frame, Some(Frame::Ready(_))),
        "the old generation's queued frames are dropped; the new one outlives their expiry"
    );
    assert!(!current.guard.as_ref().expect("guard").is_finished());
    current.stop();
}

#[tokio::test]
async fn a_gate_is_refused_once_the_epoch_moved_after_verification() {
    let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
    let daemon = open(&dir, &clock).await;
    let verified = authorized(&daemon, T0 as u64 + 60_000);
    daemon.mesh().bump_authz_epoch("phone");
    assert!(Gate::new(&daemon, &verified, None).is_none());
}
