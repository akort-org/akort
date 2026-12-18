//! `coordination_zero_knowledge`: the server relays, stores and delivers only opaque material.

mod common;

use actix_test::TestServer;
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use common::*;
use coordination_server::build_app;
use coordination_server::config::{ApnsConfig, ApnsPushType, Config, FcmConfig, PushSinkKind};
use coordination_server::crypto;
use coordination_server::push::{
    APNS_JWT_TTL_SECS, ApnsSink, FCM_TOKEN_MAX_TTL_SECS, FCM_TOKEN_REFRESH_MARGIN_SECS, FcmSink,
    MemorySink, PushError, PushSink, PushTarget, WakeupPayload, sink_for_config,
};
use coordination_server::testing::{TestHarness, harness};
use coordination_server::wire::{Platform, PrivacyMode, WakeKind};
use ed25519_dalek::SigningKey;
use hkdf::Hkdf;
use serde_json::{Value, json};
use sha2::Sha256;
use std::sync::Arc;
use x25519_dalek::{PublicKey, StaticSecret};

const ENV: &str = "env_zk";
const ADMIN_TOKEN: &str = "admin-secret-token";
const MARKERS: [&str; 4] = [
    "fn secret_code()",
    "PROMPT: refactor auth",
    "/home/user/repo/src/main.rs",
    "sk-ant-oauth-REFRESH",
];

struct Peer {
    signing: SigningKey,
    secret: StaticSecret,
}

impl Peer {
    fn new(seed: u8) -> Self {
        Self {
            signing: signing_key(seed),
            secret: StaticSecret::from([seed.wrapping_mul(17).wrapping_add(3); 32]),
        }
    }

    fn node_id(&self) -> String {
        node_id(&self.signing)
    }

    fn cipher_with(&self, other: &Peer) -> XChaCha20Poly1305 {
        let shared = self.secret.diffie_hellman(&PublicKey::from(&other.secret));
        let mut okm = [0u8; 32];
        Hkdf::<Sha256>::new(Some(b"akort-zk-test-v1"), shared.as_bytes())
            .expand(b"session-key", &mut okm)
            .unwrap();
        XChaCha20Poly1305::new(Key::from_slice(&okm))
    }
}

/// `nonce(24) || ciphertext+tag`, with a caller-supplied counter as the nonce so runs are deterministic.
fn seal(cipher: &XChaCha20Poly1305, counter: u64, plaintext: &str) -> Vec<u8> {
    let mut nonce = [0u8; 24];
    nonce[16..].copy_from_slice(&counter.to_be_bytes());
    let mut blob = nonce.to_vec();
    blob.extend(
        cipher
            .encrypt(XNonce::from_slice(&nonce), plaintext.as_bytes())
            .unwrap(),
    );
    blob
}

fn ciphertext_of(frame: &Value) -> Vec<u8> {
    crypto::b64_decode(frame["ciphertext_b64"].as_str().unwrap()).unwrap()
}

/// Everything an observer of the server could ever see.
#[derive(Default)]
struct Observed(Vec<String>);

impl Observed {
    fn record(&mut self, label: &str, text: impl ToString) {
        self.0.push(format!("{label}: {}", text.to_string()));
    }

    fn assert_no_markers(&self) {
        assert!(!self.0.is_empty());
        for marker in MARKERS {
            let needles = [
                marker.to_owned(),
                URL_SAFE_NO_PAD.encode(marker),
                STANDARD.encode(marker),
                hex::encode(marker),
            ];
            for seen in &self.0 {
                for needle in &needles {
                    assert!(
                        !seen.contains(needle.as_str()),
                        "marker {marker:?} (as {needle:?}) leaked in {seen}"
                    );
                }
            }
        }
    }
}

struct Scene {
    h: TestHarness,
    srv: TestServer,
}

impl Scene {
    fn start(config: Config) -> Self {
        let h = harness(config);
        let state = h.state.clone();
        let srv = actix_test::start(move || build_app(state.clone()));
        Self { h, srv }
    }

    fn sink(&self) -> &Arc<MemorySink> {
        &self.h.sink
    }
}

async fn call(request: awc::ClientRequest, body: Option<&Value>) -> (u16, String) {
    let mut resp = match body {
        Some(body) => request.send_json(body).await,
        None => request.send().await,
    }
    .unwrap();
    let status = resp.status().as_u16();
    let text = String::from_utf8(resp.body().await.unwrap().to_vec()).unwrap();
    (status, text)
}

fn admin_get(srv: &TestServer, path: &str) -> awc::ClientRequest {
    srv.get(path)
        .insert_header(("Authorization", format!("Bearer {ADMIN_TOKEN}")))
}

fn admin_config() -> Config {
    Config {
        admin_token: Some(ADMIN_TOKEN.to_owned()),
        ..Config::default()
    }
}

async fn register_env(
    scene: &Scene,
    sender: &SigningKey,
    environment_id: &str,
    token: &str,
    mode: PrivacyMode,
) {
    let body = registration_json(sender, environment_id, token, mode, TEST_START_MS);
    let (status, text) = call(scene.srv.put("/v1/push/registrations"), Some(&body)).await;
    assert_eq!(status, 200, "{text}");
}

async fn wake(
    scene: &Scene,
    sender: &SigningKey,
    environment_id: &str,
    kind: WakeKind,
    nonce: &str,
) -> (u16, String) {
    let sig = wakeup_sig(sender, environment_id, kind, nonce);
    call(
        scene
            .srv
            .post("/v1/wakeups")
            .insert_header(("X-Akort-Sig", sig)),
        Some(&wakeup_json(environment_id, kind, nonce)),
    )
    .await
}

fn payload_keys(payload: &coordination_server::push::WakeupPayload) -> Vec<String> {
    let value = serde_json::to_value(payload).unwrap();
    let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

#[actix_web::test]
async fn server_observes_no_plaintext_marker_anywhere() {
    let mut scene = Scene::start(admin_config());
    let mut seen = Observed::default();
    let a = Peer::new(1);
    let b = Peer::new(2);
    let c = Peer::new(3);
    let (id_a, id_b, id_c) = (a.node_id(), b.node_id(), c.node_id());
    let key_ab = a.cipher_with(&b);

    let (mut conn_a, welcome_a) = connect(&mut scene.srv, &a.signing, ENV).await;
    let (mut conn_b, welcome_b) = connect(&mut scene.srv, &b.signing, ENV).await;
    seen.record("welcome_a", &welcome_a);
    seen.record("welcome_b", &welcome_b);

    let ts = TEST_START_MS;
    let mut counter = 0u64;
    let mut next_counter = || {
        counter += 1;
        counter
    };

    // WS data frames, one marker each, then WS signal frames carrying markers inside the opaque blob.
    for marker in MARKERS {
        let sealed = seal(&key_ab, next_counter(), marker);
        let frame = data_frame(&id_a, &id_b, "sess_1", &sealed, ts);
        send_json(&mut conn_a, &frame).await;
        let got = next_relayed(&mut conn_b).await;
        assert_eq!(got, frame, "relayed byte-for-byte, no fields added");
        seen.record("ws_data", &got);
    }
    for (kind, marker) in [
        ("ice_offer", MARKERS[0]),
        ("ice_candidate", MARKERS[2]),
        ("direct_upgraded", MARKERS[1]),
    ] {
        let sdp = format!("a=candidate:1 udp {marker}");
        let sealed = seal(&key_ab, next_counter(), &sdp);
        let frame = signal_frame(&id_a, &id_b, "sess_1", kind, &sealed, ts);
        send_json(&mut conn_a, &frame).await;
        let got = next_relayed(&mut conn_b).await;
        assert_eq!(got, frame);
        seen.record("ws_signal", &got);
    }

    // POST /v1/relay: a live data frame, a live ICE answer, then a queued one for an offline node.
    let sealed = seal(&key_ab, next_counter(), MARKERS[3]);
    let frame = data_frame(&id_a, &id_b, "sess_2", &sealed, ts);
    let relay = |frame: &Value| {
        scene
            .srv
            .post("/v1/relay")
            .insert_header(("X-Akort-Node-Pub", pub_b64(&a.signing)))
            .insert_header(("X-Akort-Node-Sig", relay_sig(&a.signing, frame)))
    };
    let (status, text) = call(relay(&frame), Some(&frame)).await;
    assert_eq!((status, text.as_str()), (202, r#"{"delivered":"live"}"#));
    seen.record("relay_resp", text);
    let got = next_relayed(&mut conn_b).await;
    assert_eq!(got, frame);
    seen.record("relay_data", &got);

    let answer = format!("ice_answer {}", MARKERS[1]);
    let sealed = seal(&key_ab, next_counter(), &answer);
    let frame = signal_frame(&id_a, &id_b, "sess_2", "ice_answer", &sealed, ts);
    let (status, _) = call(relay(&frame), Some(&frame)).await;
    assert_eq!(status, 202);
    let got = next_relayed(&mut conn_b).await;
    assert_eq!(got, frame);
    seen.record("relay_signal", &got);

    let key_ac = a.cipher_with(&c);
    let sealed = seal(&key_ac, next_counter(), MARKERS[2]);
    let frame = data_frame(&id_a, &id_c, "sess_3", &sealed, ts);
    let (status, text) = call(relay(&frame), Some(&frame)).await;
    assert_eq!((status, text.as_str()), (202, r#"{"delivered":"queued"}"#));
    let (mut conn_c, welcome_c) = connect(&mut scene.srv, &c.signing, ENV).await;
    assert_eq!(welcome_c["queued"], 1);
    seen.record("welcome_c", &welcome_c);
    let got = next_relayed(&mut conn_c).await;
    assert_eq!(got, frame);
    seen.record("mailbox_flush", &got);

    // Rendezvous: sealed offer in, the same opaque bytes out exactly once.
    let offer = format!(
        "{} {} {} {}",
        MARKERS[0], MARKERS[1], MARKERS[2], MARKERS[3]
    );
    let sealed = seal(&key_ab, next_counter(), &offer);
    let handle = "zk_handle_0123456789ab";
    let create = json!({
        "handle": handle,
        "ciphertext_b64": crypto::b64_encode(&sealed),
        "ttl_secs": 120,
    });
    let (status, text) = call(scene.srv.post("/v1/rendezvous"), Some(&create)).await;
    assert_eq!(status, 201, "{text}");
    seen.record("rendezvous_create", text);
    let (status, text) = call(scene.srv.get(format!("/v1/rendezvous/{handle}")), None).await;
    assert_eq!(status, 200, "{text}");
    seen.record("rendezvous_get", &text);
    let offer_body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        ciphertext_of(&offer_body),
        sealed,
        "the same opaque bytes out"
    );

    // Push + wakeups with the privacy-critical shape.
    let sender = signing_key(9);
    register_env(&scene, &sender, ENV, "tok-zk-1", PrivacyMode::Typed).await;
    register_env(&scene, &sender, ENV, "tok-zk-2", PrivacyMode::Typed).await;
    let (status, text) = wake(
        &scene,
        &sender,
        ENV,
        WakeKind::NeedsYou,
        "zk-nonce-0000000001",
    )
    .await;
    assert_eq!((status, text.as_str()), (202, r#"{"delivered":2}"#));
    let bad = json!({
        "environment_id": ENV,
        "wake_kind": "needs_you",
        "opaque_nonce": "zk-nonce-0000000002",
        "title": MARKERS[1],
        "prompt": MARKERS[0],
    });
    let sig = wakeup_sig(&sender, ENV, WakeKind::NeedsYou, "zk-nonce-0000000002");
    let (status, text) = call(
        scene
            .srv
            .post("/v1/wakeups")
            .insert_header(("X-Akort-Sig", sig)),
        Some(&bad),
    )
    .await;
    assert_eq!(
        (status, text.as_str()),
        (400, r#"{"error":"unknown_field"}"#)
    );
    seen.record("wakeup_rejection", text);
    for (target, payload) in scene.sink().deliveries() {
        assert_eq!(
            payload_keys(&payload),
            ["environment_id", "opaque_nonce", "wake_kind"]
        );
        seen.record("sink_payload", serde_json::to_string(&payload).unwrap());
        seen.record("sink_target", serde_json::to_string(&target).unwrap());
    }
    assert_eq!(scene.sink().deliveries().len(), 2);

    // Operator surfaces, after all traffic.
    let (status, text) = call(scene.srv.get("/metrics"), None).await;
    assert_eq!(status, 200);
    assert!(
        text.contains("akort_coord_tunnel_frames_total 10"),
        "{text}"
    );
    seen.record("metrics", text);
    let (status, text) = call(admin_get(&scene.srv, "/v1/admin/overview"), None).await;
    assert_eq!(status, 200);
    let overview: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(overview["zero_knowledge"], true);
    assert_eq!(overview["connected_nodes"], 3);
    seen.record("admin_overview", text);
    let (status, text) = call(admin_get(&scene.srv, "/v1/admin/environments"), None).await;
    assert_eq!(status, 200);
    assert!(text.contains(&id_a) && text.contains("sess_1"), "{text}");
    seen.record("admin_environments", text);
    let (_, text) = call(scene.srv.get("/healthz"), None).await;
    seen.record("healthz", text);

    seen.assert_no_markers();
    drop((conn_a, conn_b, conn_c));
}

/// Server-observable only: the relay forwards flipped bytes unchanged and never inspects them.
/// Whether a receiver's AEAD rejects them is proven end to end by the repo-level
/// `coordination_e2ee_wire` gate, not here.
#[actix_web::test]
async fn tampered_ciphertext_is_relayed_byte_identical() {
    let mut scene = Scene::start(Config::default());
    let a = Peer::new(1);
    let b = Peer::new(2);
    let (id_a, id_b) = (a.node_id(), b.node_id());
    let sealed = seal(&a.cipher_with(&b), 1, MARKERS[1]);
    let (mut conn_a, _) = connect(&mut scene.srv, &a.signing, ENV).await;
    let (mut conn_b, _) = connect(&mut scene.srv, &b.signing, ENV).await;

    for index in [3, 24, sealed.len() - 1] {
        let mut tampered = sealed.clone();
        tampered[index] ^= 0x01;
        let frame = data_frame(&id_a, &id_b, "s", &tampered, TEST_START_MS);
        send_json(&mut conn_a, &frame).await;
        let got = next_relayed(&mut conn_b).await;
        assert_eq!(got, frame, "server relays tampered bytes unchanged");
        assert_eq!(ciphertext_of(&got), tampered);
    }
}

#[actix_web::test]
async fn wake_kind_downgrades_to_generic_under_every_privacy_layer() {
    let scene = Scene::start(admin_config());
    let sender = signing_key(9);
    register_env(&scene, &sender, "env_typed", "tok-t", PrivacyMode::Typed).await;
    register_env(
        &scene,
        &sender,
        "env_generic",
        "tok-g",
        PrivacyMode::Generic,
    )
    .await;

    let mut n = 0;
    let mut nonce = || {
        n += 1;
        format!("wake-nonce-{n:010}")
    };
    let mut last_kind = async |scene: &Scene, env: &str, kind: WakeKind| {
        let (status, text) = wake(scene, &sender, env, kind, &nonce()).await;
        assert_eq!(status, 202, "{text}");
        let deliveries = scene.sink().deliveries();
        let (_, payload) = deliveries.last().unwrap().clone();
        assert_eq!(payload.environment_id, env);
        assert_eq!(
            payload_keys(&payload),
            ["environment_id", "opaque_nonce", "wake_kind"]
        );
        payload.wake_kind.as_str()
    };

    assert_eq!(
        last_kind(&scene, "env_typed", WakeKind::NeedsYou).await,
        "needs_you",
        "control: typed stays typed"
    );
    assert_eq!(
        last_kind(&scene, "env_typed", WakeKind::Generic).await,
        "generic",
        "request-level generic"
    );
    for kind in [WakeKind::NeedsYou, WakeKind::WaveDone, WakeKind::CiFailed] {
        assert_eq!(
            last_kind(&scene, "env_generic", kind).await,
            "generic",
            "env registration generic overrides {kind:?}"
        );
    }

    let policy = |mode: &str| json!({ "mode": mode });
    let (status, text) = call(
        scene
            .srv
            .put("/v1/admin/wake-policy")
            .insert_header(("Authorization", format!("Bearer {ADMIN_TOKEN}"))),
        Some(&policy("generic")),
    )
    .await;
    assert_eq!(
        (status, text.as_str()),
        (200, r#"{"wake_policy":"generic"}"#)
    );
    assert_eq!(
        last_kind(&scene, "env_typed", WakeKind::CiFailed).await,
        "generic",
        "server policy generic overrides a typed env"
    );
    let (status, _) = call(
        scene
            .srv
            .put("/v1/admin/wake-policy")
            .insert_header(("Authorization", format!("Bearer {ADMIN_TOKEN}"))),
        Some(&policy("typed")),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        last_kind(&scene, "env_typed", WakeKind::WaveDone).await,
        "wave_done",
        "policy is reversible"
    );
    assert_eq!(scene.sink().deliveries().len(), 7);

    let configured = Scene::start(Config {
        wake_policy: PrivacyMode::Generic,
        ..Config::default()
    });
    register_env(
        &configured,
        &sender,
        "env_typed",
        "tok-t",
        PrivacyMode::Typed,
    )
    .await;
    let (status, text) = wake(
        &configured,
        &sender,
        "env_typed",
        WakeKind::NeedsYou,
        "cfg-nonce-0000000001",
    )
    .await;
    assert_eq!(status, 202, "{text}");
    let deliveries = configured.sink().deliveries();
    assert_eq!(deliveries[0].1.wake_kind, WakeKind::Generic);
}

#[actix_web::test]
async fn wakeup_with_extra_fields_is_rejected_and_delivers_nothing() {
    let scene = Scene::start(Config::default());
    let sender = signing_key(9);
    register_env(&scene, &sender, ENV, "tok", PrivacyMode::Typed).await;
    let nonce = "extra-nonce-00000001";
    let sig = wakeup_sig(&sender, ENV, WakeKind::NeedsYou, nonce);

    for field in ["title", "prompt", "repo", "body"] {
        let mut body = wakeup_json(ENV, WakeKind::NeedsYou, nonce);
        body[field] = json!("PROMPT: refactor auth");
        let (status, text) = call(
            scene
                .srv
                .post("/v1/wakeups")
                .insert_header(("X-Akort-Sig", sig.clone())),
            Some(&body),
        )
        .await;
        assert_eq!(
            (status, text.as_str()),
            (400, r#"{"error":"unknown_field"}"#),
            "{field}"
        );
        assert!(scene.sink().deliveries().is_empty(), "{field} delivered");
    }

    let (status, _) = wake(&scene, &sender, ENV, WakeKind::NeedsYou, nonce).await;
    assert_eq!(status, 202, "a rejected request must not burn its nonce");
    assert_eq!(scene.sink().deliveries().len(), 1);
    let (status, text) = wake(&scene, &sender, ENV, WakeKind::NeedsYou, nonce).await;
    assert_eq!((status, text.as_str()), (409, r#"{"error":"replay"}"#));
    assert_eq!(scene.sink().deliveries().len(), 1);
}

fn namespace(env: &SigningKey) -> String {
    crypto::namespace_of(env.verifying_key().as_bytes())
}

fn enroll_json(env: &SigningKey, ns: &str, operator: &SigningKey, nonce: &str) -> Value {
    enroll_json_at(env, ns, operator, nonce, TEST_START_MS)
}

fn enroll_json_at(
    env: &SigningKey,
    ns: &str,
    operator: &SigningKey,
    nonce: &str,
    issued_at_ms: u64,
) -> Value {
    let operator_pub = pub_b64(operator);
    json!({
        "env_pub_b64": pub_b64(env),
        "operator_pub_b64": operator_pub,
        "issued_at_ms": issued_at_ms,
        "nonce_b64": nonce,
        "sig_b64": sign(env, &crypto::enroll_message_v2(ns, &operator_pub, issued_at_ms, nonce)),
    })
}

/// A validly signed enrollment outside the freshness window (zero, ancient, far future) is
/// rejected before any namespace exists, so the daemon keeps getting 403 and re-enrolls.
#[actix_web::test]
async fn v2_enrollment_outside_the_freshness_window_creates_nothing() {
    let scene = Scene::start(Config::default());
    let (origin, operator) = (signing_key(30), signing_key(31));
    let ns = namespace(&origin);
    let srv = &scene.srv;
    let enroll_path = format!("/v2/ns/{ns}/signers");
    let list_path = format!("/v2/ns/{ns}/revocations");
    let forbidden = (403, r#"{"error":"signer_not_enrolled"}"#.to_owned());

    for issued_at_ms in [
        0,
        1,
        TEST_START_MS - 5 * 60 * 1000 - 1,
        TEST_START_MS + 30_000 + 1,
        TEST_START_MS + 5 * 60 * 1000,
    ] {
        let body = enroll_json_at(&origin, &ns, &operator, "bm9uY2UtMQ", issued_at_ms);
        let (status, text) = call(srv.post(enroll_path.as_str()), Some(&body)).await;
        assert_eq!(
            (status, text.as_str()),
            (409, r#"{"error":"stale_enrollment"}"#),
            "{issued_at_ms}"
        );
        assert_eq!(call(srv.get(list_path.as_str()), None).await, forbidden);
    }

    let skewed = enroll_json_at(
        &origin,
        &ns,
        &operator,
        "bm9uY2UtMw",
        TEST_START_MS + 30_000,
    );
    assert_eq!(
        call(srv.post(enroll_path.as_str()), Some(&skewed)).await.0,
        200,
        "30s of clock skew into the future is tolerated"
    );
}

/// One client address may hold 16 live namespaces. The 17th gets its own 429 code, distinct from
/// the per-IP bucket's `rate_limited`, and creates nothing.
#[actix_web::test]
async fn v2_seventeenth_live_namespace_from_one_source_is_a_namespace_quota() {
    let scene = Scene::start(Config::default());
    let srv = &scene.srv;
    let operator = signing_key(40);
    for i in 0..16u8 {
        let origin = signing_key(50 + i);
        let ns = namespace(&origin);
        let enroll = enroll_json(&origin, &ns, &operator, "bm9uY2UtMQ");
        let (status, text) = call(srv.post(format!("/v2/ns/{ns}/signers")), Some(&enroll)).await;
        assert_eq!(status, 200, "{i}: {text}");
        let revocation = revocation_v2_json(&operator, &ns, "dev-1", "bm9uY2UtMg");
        let (status, text) = call(
            srv.post(format!("/v2/ns/{ns}/revocations")),
            Some(&revocation),
        )
        .await;
        assert_eq!(status, 202, "{i}: {text}");
        // Keeps the per-IP bucket (30 per minute) from answering instead of the quota.
        scene.h.clock.advance(4_000);
    }

    // Enrolling is free: only a namespace's first live envelope is charged to its source.
    let origin = signing_key(70);
    let ns = namespace(&origin);
    let enroll = enroll_json(&origin, &ns, &operator, "bm9uY2UtMQ");
    let (status, text) = call(srv.post(format!("/v2/ns/{ns}/signers")), Some(&enroll)).await;
    assert_eq!(status, 200, "{text}");
    let revocation = revocation_v2_json(&operator, &ns, "dev-1", "bm9uY2UtMg");
    let (status, text) = call(
        srv.post(format!("/v2/ns/{ns}/revocations")),
        Some(&revocation),
    )
    .await;
    assert_eq!(
        (status, text.as_str()),
        (429, r#"{"error":"namespace_quota"}"#)
    );
    let (status, text) = call(srv.get(format!("/v2/ns/{ns}/revocations")), None).await;
    assert_eq!((status, text.as_str()), (200, r#"{"revocations":[]}"#));
}

/// Sixteen abandoned enrollments from one address must not lock out the next origin there.
#[actix_web::test]
async fn v2_abandoned_enrollments_do_not_consume_the_namespace_quota() {
    let scene = Scene::start(Config::default());
    let srv = &scene.srv;
    let operator = signing_key(41);
    for i in 0..17u8 {
        let origin = signing_key(80 + i);
        let ns = namespace(&origin);
        let enroll = enroll_json(&origin, &ns, &operator, "bm9uY2UtMQ");
        let (status, text) = call(srv.post(format!("/v2/ns/{ns}/signers")), Some(&enroll)).await;
        assert_eq!(status, 200, "{i}: {text}");
        scene.h.clock.advance(4_000);
    }
    let origin = signing_key(99);
    let ns = namespace(&origin);
    let enroll = enroll_json(&origin, &ns, &operator, "bm9uY2UtMQ");
    assert_eq!(
        call(srv.post(format!("/v2/ns/{ns}/signers")), Some(&enroll))
            .await
            .0,
        200
    );
    let revocation = revocation_v2_json(&operator, &ns, "dev-1", "bm9uY2UtMg");
    let (status, text) = call(
        srv.post(format!("/v2/ns/{ns}/revocations")),
        Some(&revocation),
    )
    .await;
    assert_eq!(status, 202, "{text}");
}

fn revocation_v2_json(operator: &SigningKey, ns: &str, device_id: &str, nonce: &str) -> Value {
    let message = crypto::revocation_message_v2(ns, ENV, device_id, TEST_START_MS, nonce);
    json!({
        "environment_id": ENV,
        "device_id": device_id,
        "operator_pub_b64": pub_b64(operator),
        "issued_at_ms": TEST_START_MS,
        "nonce_b64": nonce,
        "signature_b64": sign(operator, &message),
    })
}

/// The attacker controls its own namespace and uses the victim's `environment_id`; nothing it
/// does reaches the victim's namespace, and legacy v1 neither sees nor feeds v2.
#[actix_web::test]
async fn v2_namespaces_isolate_an_attacker_using_the_same_environment_id() {
    let scene = Scene::start(Config::default());
    let (origin, operator, attacker) = (signing_key(20), signing_key(21), signing_key(22));
    let (ns, ns_x) = (namespace(&origin), namespace(&attacker));
    let srv = &scene.srv;
    let post =
        |path: String, body: Value| async move { call(srv.post(path.as_str()), Some(&body)).await };

    let enroll = post(
        format!("/v2/ns/{ns}/signers"),
        enroll_json(&origin, &ns, &operator, "bm9uY2UtMQ"),
    );
    assert_eq!(enroll.await, (200, r#"{"enrolled":true}"#.to_owned()));
    let squat = post(
        format!("/v2/ns/{ns}/signers"),
        enroll_json(&attacker, &ns, &attacker, "bm9uY2UtMg"),
    );
    assert_eq!(
        squat.await,
        (403, r#"{"error":"namespace_mismatch"}"#.to_owned())
    );
    let own = post(
        format!("/v2/ns/{ns_x}/signers"),
        enroll_json(&attacker, &ns_x, &attacker, "bm9uY2UtMw"),
    );
    assert_eq!(own.await.0, 200);

    let hostile = revocation_v2_json(&attacker, &ns_x, "dev-victim", "bm9uY2UtNA");
    assert_eq!(
        post(format!("/v2/ns/{ns_x}/revocations"), hostile.clone())
            .await
            .0,
        202
    );
    let (status, text) = post(format!("/v2/ns/{ns}/revocations"), hostile).await;
    assert_eq!(
        (status, text.as_str()),
        (400, r#"{"error":"bad_signature"}"#)
    );
    let unenrolled = revocation_v2_json(&attacker, &ns, "dev-victim", "bm9uY2UtNQ");
    let (status, text) = post(format!("/v2/ns/{ns}/revocations"), unenrolled).await;
    assert_eq!(
        (status, text.as_str()),
        (403, r#"{"error":"signer_not_enrolled"}"#)
    );

    let genuine = revocation_v2_json(&operator, &ns, "dev-lost", "bm9uY2UtNg");
    assert_eq!(
        post(format!("/v2/ns/{ns}/revocations"), genuine.clone())
            .await
            .0,
        202
    );
    let legacy = revocation_json(&attacker, ENV, "dev-victim", TEST_START_MS, "bm9uY2UtNw");
    assert_eq!(
        post("/v1/revocations".to_owned(), legacy.clone()).await.0,
        202
    );

    let list = |path: String| async move {
        let (status, text) = call(srv.get(path.as_str()), None).await;
        assert_eq!(status, 200, "{text}");
        serde_json::from_str::<Value>(&text).unwrap()["revocations"].clone()
    };
    assert_eq!(
        list(format!("/v2/ns/{ns}/revocations")).await,
        json!([genuine])
    );
    let attacker_view = list(format!("/v2/ns/{ns_x}/revocations")).await;
    assert_eq!(attacker_view.as_array().unwrap().len(), 1);
    assert_ne!(attacker_view[0], genuine);
    assert_eq!(
        list(format!("/v1/revocations/{ENV}")).await,
        json!([legacy])
    );

    let unknown = namespace(&signing_key(23));
    let (status, text) = call(srv.get(format!("/v2/ns/{unknown}/revocations")), None).await;
    assert_eq!(
        (status, text.as_str()),
        (403, r#"{"error":"signer_not_enrolled"}"#)
    );
}

#[test]
fn leak_detector_catches_plain_base64_and_hex_markers() {
    for leaked in [
        MARKERS[1].to_owned(),
        URL_SAFE_NO_PAD.encode(MARKERS[3]),
        STANDARD.encode(MARKERS[0]),
        hex::encode(MARKERS[2]),
    ] {
        let mut seen = Observed::default();
        seen.record("probe", format!(r#"{{"x":"{leaked}"}}"#));
        let caught = std::panic::catch_unwind(|| seen.assert_no_markers());
        assert!(caught.is_err(), "{leaked} should be detected");
    }
}

// ---- Real provider sinks against local mock APNs / FCM / OAuth2 servers ----

/// Throwaway RSA-2048 key generated for these tests only; it signs nothing real.
const FCM_TEST_KEY_DER_B64: &str = concat!(
    "MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQCkmZvluzLyPcbwHu6GZU0oipwO",
    "Tr4449St7eK9a33voSgwGDsGOqKL9vTkamd+D5C0ktqldbkfh2fxGOTUjHq5JHPV5CSsZj2dJ9ni",
    "4WkoCuMLlc1cG6ZffOq1Ssst5eClJutBh+mgGyG1Q1W46la7FBXaDgt8wrFo6DJwx8fwg8JvokW6",
    "9pYg5OgBdrY2wEgC5S4w092AZj1GBpcSJ921AlrB4yRKyxp7ZRq5uNMvaL3X5sjWe7Z3IjCxfo4r",
    "b/jYduvHddzySU82NudqOEFwmF7f0Zji7jRzYUuzlQAE9Zcmk+9DHYK1qGP7KUtEmxspmwlBpS44",
    "gwNMoqHCziDHAgMBAAECggEAJs23vO7m0cjSj2UbYj+bcwVKSO0zVwIO73n3TCR9KfLaIIx1zcAg",
    "9dIgZYDYKRXOTWOZfAxGujIXxPTTbXA4tlDrpe8E3ke0Gsp8SUpOmgwG/oIwSZiTHku6oUaio41f",
    "6k9EgsxhvUboKW1YViGYlL3lcOSCvMTBQjQLQB84+XAVqkJ/0iJC2z9evJKjCa5pAlGwbkTdOYq0",
    "OuqgWmJEcUGbdDkl/+SVo68otEWH7o3K/AGxuLG8cwl3wt2527HQ8D1OnGxiOwD/2ZmImv3RyBJY",
    "zRI3Gpnfc6HXP1jAuD1MhMDGKbmTs5g0psE6bmDFGlUNq/atdTA+yNXiOBeqIQKBgQDPCZHTYTpe",
    "V0ct+5IopBtnqJzUFnvu2mMDGVwnKROkmL4G3qVopvQYWdDcv+T0OQ8YgBvlvAwYs1l7PHY8IUbX",
    "giJxmHAak1Eojl2mKg4EWuTEM+NzMbiZEQYvKqTFp+ebAZ+ZJhdPnbaXCSEAA2npYUnvRUZgqrJj",
    "br8t7GDV2QKBgQDLhs2SDeDaedAypodWydzvt5dG6oCRuDUKB5GgxiPZ4Fm5S9n6/BzoFE9n1w+N",
    "G2/9Q7LumJsTbdsFhA2T3RjIOaCd8f8v1vqfTi8uaz0l9JfrJKOuPsOCCnuKRap4DVrJ+IbL2TnO",
    "h6h+H+YkFzfUtZ+spJQzILFO9MbNgzdnnwKBgCZUSjgNBwZSOC5OJcf6Ycx2DdrB8t3MdoorVsE1",
    "PJq7YGrbK1pNlmEvt5g2uodwTNgnV4LXppGoGofTMLx/GKNrRz8qjo6M+Xh9qt7JaGDsBvA//vrj",
    "mJ5V5YQz699f72PmEAsFX0lxFE2v9fkPqLr5NPvkIlxhHbeE2EYDPgY5AoGAMGylcq+8pR7Ai5yV",
    "rO+gkqSi6KuY5ZLng7hjTNZ35zn6/xxuA8qCcjGK5xEDUTaLAb5ez2gd1ZSYvQo7VMgRQmp7rbjL",
    "V62VuduXXDsFtIcqsjbofufOCp3F4RNMSP4ccNuh7tSDbYFXdJLQZhvkG8cO87vAyx1nMnsI5hLn",
    "Vs8CgYBEg3LG24GzN3QVmcgj4QIuy/JZEHuSpy84Hm9hFfqSh+Ful0jlH+m1grPgH/jfXhAgL7fp",
    "RWgehBqkDKLH1KcIMq88BDTK+x/3tN88nLvO4SE3ZdgFu6EX9CYqUS3ObY9WJujSSw1WQD/4lLDj",
    "XXjganGUXGqhhHL45RHCZuGZyA==",
);

/// Armored at runtime so no private-key armor appears in source.
fn fcm_test_key_pem() -> String {
    pem::encode(&pem::Pem::new(
        "PRIVATE KEY",
        STANDARD.decode(FCM_TEST_KEY_DER_B64).unwrap(),
    ))
}
const FCM_PROJECT: &str = "akort-zk-test";
const FCM_CLIENT_EMAIL: &str = "push@akort-zk-test.iam.gserviceaccount.com";
const JWT_BEARER_FORM: &str = "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer";

#[derive(Debug, Clone)]
struct ProviderRequest {
    path: String,
    headers: std::collections::BTreeMap<String, String>,
    body: String,
}

impl ProviderRequest {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", String::as_str)
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

/// One mock for every provider endpoint: `/token` mints access tokens, everything else replies from `script`.
#[derive(Default)]
struct MockProvider {
    requests: std::sync::Mutex<Vec<ProviderRequest>>,
    script: std::sync::Mutex<std::collections::VecDeque<(u16, Value)>>,
    tokens_issued: std::sync::atomic::AtomicUsize,
}

impl MockProvider {
    fn reply(&self, status: u16, body: Value) {
        self.script.lock().unwrap().push_back((status, body));
    }

    fn requests_to(&self, path_prefix: &str) -> Vec<ProviderRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path.starts_with(path_prefix))
            .cloned()
            .collect()
    }

    fn all_requests(&self) -> Vec<ProviderRequest> {
        self.requests.lock().unwrap().clone()
    }
}

async fn mock_provider_handler(
    mock: actix_web::web::Data<MockProvider>,
    req: actix_web::HttpRequest,
    body: actix_web::web::Bytes,
) -> actix_web::HttpResponse {
    let recorded = ProviderRequest {
        path: req.path().to_owned(),
        headers: req
            .headers()
            .iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
            .collect(),
        body: String::from_utf8_lossy(&body).into_owned(),
    };
    mock.requests.lock().unwrap().push(recorded.clone());
    if recorded.path == "/token" {
        if !recorded.body.starts_with(JWT_BEARER_FORM) {
            return actix_web::HttpResponse::BadRequest()
                .json(json!({"error": "unsupported_grant_type"}));
        }
        let n = mock
            .tokens_issued
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        return actix_web::HttpResponse::Ok().json(
            json!({"access_token": format!("at-{n}"), "expires_in": 3600, "token_type": "Bearer"}),
        );
    }
    let (status, reply) = mock
        .script
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or((200, json!({})));
    actix_web::HttpResponse::build(actix_web::http::StatusCode::from_u16(status).unwrap())
        .json(reply)
}

fn start_mock_provider() -> (actix_web::web::Data<MockProvider>, TestServer, String) {
    let mock = actix_web::web::Data::new(MockProvider::default());
    let data = mock.clone();
    let srv = actix_test::start(move || {
        actix_web::App::new()
            .app_data(data.clone())
            .default_service(actix_web::web::to(mock_provider_handler))
    });
    let base = format!("http://{}", srv.addr());
    (mock, srv, base)
}

/// A coordination server wired to a real provider sink and a manual clock.
struct ProviderScene {
    state: actix_web::web::Data<coordination_server::state::AppState>,
    clock: Arc<coordination_server::clock::ManualClock>,
    srv: TestServer,
}

impl ProviderScene {
    fn start(
        sink: Arc<dyn coordination_server::push::PushSink>,
        clock: Arc<coordination_server::clock::ManualClock>,
    ) -> Self {
        let state = actix_web::web::Data::new(coordination_server::state::AppState::new(
            Config::default(),
            clock.clone(),
            sink,
        ));
        let app_state = state.clone();
        let srv = actix_test::start(move || build_app(app_state.clone()));
        Self { state, clock, srv }
    }

    async fn register(&self, sender: &SigningKey, platform: Platform, token: &str) {
        let message = crypto::push_mutation_message(
            crypto::PushOp::Register,
            ENV,
            platform,
            token,
            PrivacyMode::Typed,
            TEST_START_MS,
        );
        let body = json!({
            "environment_id": ENV,
            "platform": platform.as_str(),
            "push_token": token,
            "privacy_mode": "typed",
            "sender_pub_b64": pub_b64(sender),
            "issued_at_ms": TEST_START_MS,
            "sig_b64": sign(sender, &message),
        });
        let (status, text) = call(self.srv.put("/v1/push/registrations"), Some(&body)).await;
        assert_eq!(status, 200, "{text}");
    }

    async fn wake(&self, sender: &SigningKey, nonce: &str) -> (u16, String) {
        let kind = WakeKind::NeedsYou;
        let sig = wakeup_sig(sender, ENV, kind, nonce);
        call(
            self.srv
                .post("/v1/wakeups")
                .insert_header(("X-Akort-Sig", sig)),
            Some(&wakeup_json(ENV, kind, nonce)),
        )
        .await
    }

    fn registered_tokens(&self) -> Vec<String> {
        self.state
            .push
            .wake_route(ENV)
            .map(|route| route.targets.into_iter().map(|t| t.push_token).collect())
            .unwrap_or_default()
    }
}

fn wake_nonce(n: u32) -> String {
    format!("provider-nonce-{n:08}")
}

/// Splits a compact JWS and verifies its signature with `verify(signing_input, signature)`.
fn verified_jwt(jwt: &str, verify: impl Fn(&[u8], &[u8]) -> bool) -> (Value, Value) {
    let parts: Vec<&str> = jwt.split('.').collect();
    assert_eq!(parts.len(), 3, "compact JWS");
    let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).unwrap();
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    assert!(
        verify(signing_input.as_bytes(), &decode(parts[2])),
        "JWT signature does not verify"
    );
    (
        serde_json::from_slice(&decode(parts[0])).unwrap(),
        serde_json::from_slice(&decode(parts[1])).unwrap(),
    )
}

fn expected_akort(nonce: &str) -> Value {
    json!({"environment_id": ENV, "wake_kind": "needs_you", "opaque_nonce": nonce})
}

fn observe_provider_traffic(seen: &mut Observed, mock: &MockProvider) {
    for req in mock.all_requests() {
        seen.record("provider_path", &req.path);
        seen.record("provider_body", &req.body);
        for (name, value) in &req.headers {
            seen.record("provider_header", format!("{name}: {value}"));
        }
    }
}

#[actix_web::test]
async fn apns_sink_delivers_es256_signed_zero_knowledge_wakeups_and_prunes_dead_tokens() {
    use ring::signature::{
        ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair,
        UnparsedPublicKey,
    };

    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let public_key =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap()
            .public_key()
            .as_ref()
            .to_vec();
    let p8 = pem::encode(&pem::Pem::new("PRIVATE KEY", pkcs8.as_ref().to_vec()));
    let verify_es256 = |input: &[u8], sig: &[u8]| {
        sig.len() == 64
            && UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &public_key)
                .verify(input, sig)
                .is_ok()
    };
    let (mock, _mock_srv, base_url) = start_mock_provider();
    let apns_config = |push_type| ApnsConfig {
        key_id: "KEYID12345".into(),
        team_id: "TEAMID6789".into(),
        topic: "dev.akort.app".into(),
        private_key_pem: p8.clone(),
        base_url: base_url.clone(),
        push_type,
    };
    let clock = Arc::new(coordination_server::clock::ManualClock::new(TEST_START_MS));
    let sink = ApnsSink::with_clock(apns_config(ApnsPushType::Alert), clock.clone()).unwrap();
    assert!(sink.ready());
    let scene = ProviderScene::start(Arc::new(sink), clock);
    let mut seen = Observed::default();
    let sender = signing_key(21);
    let token = "a1b2c3d4e5f60718293a4b5c6d7e8f90";

    let (status, text) = call(scene.srv.get("/readyz"), None).await;
    assert_eq!(status, 200, "{text}");
    scene.register(&sender, Platform::Apns, token).await;

    let (status, text) = scene.wake(&sender, &wake_nonce(1)).await;
    assert_eq!((status, text.as_str()), (202, r#"{"delivered":1}"#));
    seen.record("wake_resp", &text);
    let sent = mock.requests_to("/3/device/");
    assert_eq!(sent.len(), 1);
    let first = &sent[0];
    assert_eq!(first.path, format!("/3/device/{token}"));
    assert_eq!(first.header("apns-topic"), "dev.akort.app");
    assert_eq!(first.header("apns-push-type"), "alert");
    assert_eq!(first.header("apns-priority"), "10");
    assert_eq!(first.header("content-type"), "application/json");
    assert_eq!(
        first.json(),
        json!({
            "aps": {"alert": {"loc-key": "AKORT_WAKE_NEEDS_YOU"}, "content-available": 1, "sound": "default"},
            "akort": expected_akort(&wake_nonce(1)),
        })
    );
    let jwt_1 = first
        .header("authorization")
        .strip_prefix("bearer ")
        .unwrap()
        .to_owned();
    let (header, claims) = verified_jwt(&jwt_1, verify_es256);
    assert_eq!(header, json!({"alg": "ES256", "kid": "KEYID12345"}));
    assert_eq!(
        claims,
        json!({"iss": "TEAMID6789", "iat": TEST_START_MS / 1000})
    );

    let (status, _) = scene.wake(&sender, &wake_nonce(2)).await;
    assert_eq!(status, 202);
    let bearer = |req: &ProviderRequest| req.header("authorization").to_owned();
    assert_eq!(
        bearer(&mock.requests_to("/3/device/")[1]),
        format!("bearer {jwt_1}"),
        "JWT reused within its TTL"
    );

    scene.clock.advance(APNS_JWT_TTL_SECS * 1000);
    let (status, _) = scene.wake(&sender, &wake_nonce(3)).await;
    assert_eq!(status, 202);
    let jwt_2 = bearer(&mock.requests_to("/3/device/")[2])
        .strip_prefix("bearer ")
        .unwrap()
        .to_owned();
    assert_ne!(jwt_2, jwt_1, "JWT refreshed once the clock passes its TTL");
    let (_, claims) = verified_jwt(&jwt_2, verify_es256);
    assert_eq!(
        claims["iat"],
        json!(TEST_START_MS / 1000 + APNS_JWT_TTL_SECS)
    );

    mock.reply(503, json!({"reason": "ServiceUnavailable"}));
    mock.reply(503, json!({"reason": "ServiceUnavailable"}));
    let (status, text) = scene.wake(&sender, &wake_nonce(4)).await;
    assert_eq!(
        (status, text.as_str()),
        (202, r#"{"delivered":1}"#),
        "two 503s then success"
    );
    assert_eq!(mock.requests_to("/3/device/").len(), 6);

    for _ in 0..3 {
        mock.reply(503, json!({"reason": "ServiceUnavailable"}));
    }
    let (status, text) = scene.wake(&sender, &wake_nonce(5)).await;
    assert_eq!(
        (status, text.as_str()),
        (202, r#"{"delivered":0}"#),
        "retries are bounded"
    );
    assert_eq!(mock.requests_to("/3/device/").len(), 9);
    assert_eq!(
        scene.registered_tokens(),
        [token],
        "a provider outage never prunes"
    );

    mock.reply(403, json!({"reason": "ExpiredProviderToken"}));
    let (status, text) = scene.wake(&sender, &wake_nonce(6)).await;
    assert_eq!(
        (status, text.as_str()),
        (202, r#"{"delivered":1}"#),
        "403 re-mints the JWT and retries once"
    );
    let sent = mock.requests_to("/3/device/");
    assert_eq!(sent.len(), 11);
    assert_eq!(bearer(&sent[9]), format!("bearer {jwt_2}"));
    let jwt_3 = bearer(&sent[10])
        .strip_prefix("bearer ")
        .unwrap()
        .to_owned();
    assert_ne!(jwt_3, jwt_2);
    verified_jwt(&jwt_3, verify_es256);

    mock.reply(403, json!({"reason": "InvalidProviderToken"}));
    mock.reply(403, json!({"reason": "InvalidProviderToken"}));
    let (_, text) = scene.wake(&sender, &wake_nonce(7)).await;
    assert_eq!(text, r#"{"delivered":0}"#, "a second 403 is a rejection");
    assert_eq!(mock.requests_to("/3/device/").len(), 13);

    mock.reply(400, json!({"reason": "BadTopic"}));
    let (_, text) = scene.wake(&sender, &wake_nonce(8)).await;
    assert_eq!(text, r#"{"delivered":0}"#);
    assert_eq!(
        scene.registered_tokens(),
        [token],
        "only token reasons prune"
    );

    mock.reply(
        410,
        json!({"reason": "Unregistered", "timestamp": 1_700_000_000_000u64}),
    );
    let (status, text) = scene.wake(&sender, &wake_nonce(9)).await;
    assert_eq!((status, text.as_str()), (202, r#"{"delivered":0}"#));
    assert_eq!(
        mock.requests_to("/3/device/").len(),
        15,
        "410 is never retried"
    );
    assert!(
        scene.registered_tokens().is_empty(),
        "410 Unregistered pruned the token"
    );
    let (status, _) = scene.wake(&sender, &wake_nonce(10)).await;
    assert_eq!(
        status, 404,
        "the pruned environment has nothing left to wake"
    );

    let background =
        ApnsSink::with_clock(apns_config(ApnsPushType::Background), scene.clock.clone()).unwrap();
    let target = PushTarget {
        platform: Platform::Apns,
        push_token: "ffee0011".into(),
    };
    let payload = WakeupPayload {
        environment_id: ENV.into(),
        wake_kind: WakeKind::NeedsYou,
        opaque_nonce: wake_nonce(11),
    };
    background.deliver(&target, &payload).await.unwrap();
    let last = mock.requests_to("/3/device/").pop().unwrap();
    assert_eq!(last.path, "/3/device/ffee0011");
    assert_eq!(last.header("apns-push-type"), "background");
    assert_eq!(last.header("apns-priority"), "5");
    assert_eq!(
        last.json(),
        json!({"aps": {"content-available": 1}, "akort": expected_akort(&wake_nonce(11))})
    );
    let apns_target = |token: &str| PushTarget {
        platform: Platform::Apns,
        push_token: token.into(),
    };
    mock.reply(400, json!({"reason": "BadDeviceToken"}));
    assert_eq!(
        background.deliver(&apns_target("dead0001"), &payload).await,
        Err(PushError::InvalidToken)
    );
    assert_eq!(
        background.deliver(&apns_target("ff/../x"), &payload).await,
        Err(PushError::InvalidToken)
    );
    assert!(
        mock.all_requests().iter().all(|r| !r.path.contains("..")),
        "a malformed token never reaches the provider"
    );

    observe_provider_traffic(&mut seen, &mock);
    seen.assert_no_markers();
}

#[actix_web::test]
async fn fcm_sink_exchanges_rs256_assertions_and_sends_data_only_wakeups() {
    use ring::signature::{KeyPair, RSA_PKCS1_2048_8192_SHA256, RsaKeyPair, UnparsedPublicKey};

    let der = STANDARD.decode(FCM_TEST_KEY_DER_B64).unwrap();
    let public_key = RsaKeyPair::from_pkcs8(&der)
        .unwrap()
        .public_key()
        .as_ref()
        .to_vec();
    let verify_rs256 = |input: &[u8], sig: &[u8]| {
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, &public_key)
            .verify(input, sig)
            .is_ok()
    };
    let (mock, _mock_srv, base_url) = start_mock_provider();
    let token_url = format!("{base_url}/token");
    let clock = Arc::new(coordination_server::clock::ManualClock::new(TEST_START_MS));
    let sink = FcmSink::with_clock(
        FcmConfig {
            project_id: FCM_PROJECT.into(),
            client_email: FCM_CLIENT_EMAIL.into(),
            private_key_pem: fcm_test_key_pem(),
            token_url: token_url.clone(),
            base_url: base_url.clone(),
        },
        clock.clone(),
    )
    .unwrap();
    assert!(sink.ready());
    let scene = ProviderScene::start(Arc::new(sink), clock);
    let mut seen = Observed::default();
    let sender = signing_key(22);
    let token = "fcm-token:APA91bE-x_yZ";
    let send_path = format!("/v1/projects/{FCM_PROJECT}/messages:send");

    let (status, _) = call(scene.srv.get("/readyz"), None).await;
    assert_eq!(status, 200);
    scene.register(&sender, Platform::Fcm, token).await;

    let (status, text) = scene.wake(&sender, &wake_nonce(1)).await;
    assert_eq!((status, text.as_str()), (202, r#"{"delivered":1}"#));
    seen.record("wake_resp", &text);

    let exchanges = mock.requests_to("/token");
    assert_eq!(exchanges.len(), 1);
    let exchange = &exchanges[0];
    assert_eq!(
        exchange.header("content-type"),
        "application/x-www-form-urlencoded"
    );
    let assertion = exchange
        .body
        .strip_prefix(&format!("{JWT_BEARER_FORM}&assertion="))
        .expect("jwt-bearer grant with an assertion");
    let (header, claims) = verified_jwt(assertion, verify_rs256);
    let iat = TEST_START_MS / 1000;
    assert_eq!(header, json!({"alg": "RS256", "typ": "JWT"}));
    assert_eq!(
        claims,
        json!({
            "iss": FCM_CLIENT_EMAIL,
            "scope": "https://www.googleapis.com/auth/firebase.messaging",
            "aud": token_url,
            "iat": iat,
            "exp": iat + 3600,
        })
    );

    let sends = mock.requests_to("/v1/");
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].path, send_path);
    assert_eq!(sends[0].header("authorization"), "Bearer at-1");
    assert_eq!(
        sends[0].json(),
        json!({"message": {
            "token": token,
            "data": expected_akort(&wake_nonce(1)),
            "android": {"priority": "HIGH"},
        }})
    );
    assert!(
        sends[0].json()["message"].get("notification").is_none(),
        "data-only"
    );

    let token_requests = || mock.requests_to("/token").len();
    let last_bearer = || {
        mock.requests_to("/v1/")
            .pop()
            .unwrap()
            .header("authorization")
            .to_owned()
    };
    scene
        .clock
        .advance((FCM_TOKEN_MAX_TTL_SECS - FCM_TOKEN_REFRESH_MARGIN_SECS - 1) * 1000);
    let (status, _) = scene.wake(&sender, &wake_nonce(2)).await;
    assert_eq!(status, 202);
    assert_eq!(
        (token_requests(), last_bearer()),
        (1, "Bearer at-1".to_owned()),
        "access token cached"
    );

    scene.clock.advance(1000);
    let (status, _) = scene.wake(&sender, &wake_nonce(3)).await;
    assert_eq!(status, 202);
    assert_eq!(
        (token_requests(), last_bearer()),
        (2, "Bearer at-2".to_owned()),
        "refreshed inside the margin"
    );

    mock.reply(503, json!({"error": {"status": "UNAVAILABLE"}}));
    let (_, text) = scene.wake(&sender, &wake_nonce(4)).await;
    assert_eq!(text, r#"{"delivered":1}"#, "503 retried");
    assert_eq!(mock.requests_to("/v1/").len(), 5);

    mock.reply(401, json!({"error": {"status": "UNAUTHENTICATED"}}));
    let (_, text) = scene.wake(&sender, &wake_nonce(5)).await;
    assert_eq!(
        text, r#"{"delivered":1}"#,
        "401 refreshes the token and retries once"
    );
    let sends = mock.requests_to("/v1/");
    assert_eq!(sends.len(), 7);
    assert_eq!(sends[5].header("authorization"), "Bearer at-2");
    assert_eq!(sends[6].header("authorization"), "Bearer at-3");
    assert_eq!(token_requests(), 3);

    mock.reply(401, json!({"error": {"status": "UNAUTHENTICATED"}}));
    mock.reply(401, json!({"error": {"status": "UNAUTHENTICATED"}}));
    let (_, text) = scene.wake(&sender, &wake_nonce(6)).await;
    assert_eq!(text, r#"{"delivered":0}"#, "a second 401 is a rejection");
    assert_eq!(scene.registered_tokens(), [token]);

    mock.reply(400, json!({"error": {"status": "INVALID_ARGUMENT", "details": [
        {"@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError", "errorCode": "INVALID_ARGUMENT"}
    ]}}));
    let (_, text) = scene.wake(&sender, &wake_nonce(7)).await;
    assert_eq!(text, r#"{"delivered":0}"#);
    assert_eq!(
        scene.registered_tokens(),
        [token],
        "only UNREGISTERED prunes a 400"
    );

    let mut gateway_nonce = 100;
    let mut next_nonce = || {
        gateway_nonce += 1;
        gateway_nonce
    };
    for gateway_404 in [
        json!({"error": {"code": 404, "status": "NOT_FOUND", "message": "Requested entity was not found."}}),
        json!("<html>404 Not Found</html>"),
    ] {
        let sends_before = mock.requests_to("/v1/").len();
        mock.reply(404, gateway_404);
        let (status, text) = scene.wake(&sender, &wake_nonce(next_nonce())).await;
        assert_eq!((status, text.as_str()), (202, r#"{"delivered":0}"#));
        assert_eq!(
            mock.requests_to("/v1/").len(),
            sends_before + 1,
            "a rejection is not retried"
        );
        assert_eq!(
            scene.registered_tokens(),
            [token],
            "a 404 without UNREGISTERED (wrong project, gateway) never prunes"
        );
    }

    let sends_before = mock.requests_to("/v1/").len();
    mock.reply(404, json!({"error": {"code": 404, "status": "NOT_FOUND", "details": [
        {"@type": "type.googleapis.com/google.firebase.fcm.v1.FcmError", "errorCode": "UNREGISTERED"}
    ]}}));
    let (status, text) = scene.wake(&sender, &wake_nonce(8)).await;
    assert_eq!((status, text.as_str()), (202, r#"{"delivered":0}"#));
    assert_eq!(
        mock.requests_to("/v1/").len(),
        sends_before + 1,
        "404 is never retried"
    );
    assert!(
        scene.registered_tokens().is_empty(),
        "404 UNREGISTERED pruned the token"
    );
    let (status, _) = scene.wake(&sender, &wake_nonce(9)).await;
    assert_eq!(status, 404);

    observe_provider_traffic(&mut seen, &mock);
    seen.assert_no_markers();
}

#[actix_web::test]
async fn unconfigured_provider_sinks_fail_closed_and_report_not_ready() {
    let target = |platform| PushTarget {
        platform,
        push_token: "abc123".into(),
    };
    let payload = WakeupPayload {
        environment_id: ENV.into(),
        wake_kind: WakeKind::Generic,
        opaque_nonce: wake_nonce(1),
    };
    let clock = || Arc::new(coordination_server::clock::ManualClock::new(TEST_START_MS));
    let sinks: [(Arc<dyn coordination_server::push::PushSink>, Platform); 4] = [
        (Arc::new(ApnsSink::unconfigured()), Platform::Apns),
        (Arc::new(FcmSink::unconfigured()), Platform::Fcm),
        (
            sink_for_config(&Config {
                push_sink: PushSinkKind::Apns,
                ..Config::default()
            }),
            Platform::Apns,
        ),
        (
            sink_for_config(&Config {
                push_sink: PushSinkKind::Fcm,
                ..Config::default()
            }),
            Platform::Fcm,
        ),
    ];
    for (sink, platform) in sinks {
        assert!(!sink.ready());
        assert_eq!(
            sink.deliver(&target(platform), &payload).await,
            Err(PushError::Unavailable)
        );
        let scene = ProviderScene::start(sink, clock());
        let (status, text) = call(scene.srv.get("/readyz"), None).await;
        assert_eq!((status, text.as_str()), (503, r#"{"status":"not_ready"}"#));
    }
}
