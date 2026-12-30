//! HTTP contract tests: every route through the real `build_app` with a manual clock.

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use actix_web::http::StatusCode;
use actix_web::test::{self, TestRequest};
use common::*;
use coordination_server::build_app;
use coordination_server::clock::{Clock, ManualClock};
use coordination_server::config::Config;
use coordination_server::crypto::{self, PushOp};
use coordination_server::push::ApnsSink;
use coordination_server::ratelimit::{BUCKET_CAPACITY, MISS_THRESHOLD};
use coordination_server::state::AppState;
use coordination_server::testing::{TestHarness, harness};
use coordination_server::wire::{PrivacyMode, WakeKind};
use serde_json::{Value, json};

const TOKEN: &str = "portal-token";

fn ip(last: u8) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, last], 4000))
}

fn handle(n: u32) -> String {
    format!("handle_{n:016}")
}

fn offer(handle: &str, ttl_secs: u64) -> Value {
    json!({ "handle": handle, "ciphertext_b64": crypto::b64_encode(b"opaque-offer"), "ttl_secs": ttl_secs })
}

macro_rules! send {
    ($app:expr, $req:expr) => {{
        let resp = test::call_service(&$app, $req.to_request()).await;
        let status = resp.status();
        let retry_after = resp
            .headers()
            .get("retry-after")
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = test::read_body(resp).await;
        let body = serde_json::from_slice::<Value>(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, body, retry_after)
    }};
}

macro_rules! app {
    ($h:expr) => {
        test::init_service(build_app($h.state.clone())).await
    };
}

fn post(path: &str, body: &Value, from: SocketAddr) -> TestRequest {
    TestRequest::post().uri(path).peer_addr(from).set_json(body)
}

fn get(path: &str, from: SocketAddr) -> TestRequest {
    TestRequest::get().uri(path).peer_addr(from)
}

fn admin_config() -> Config {
    Config {
        admin_token: Some(TOKEN.to_owned()),
        ..Config::default()
    }
}

fn bearer(request: TestRequest) -> TestRequest {
    request.insert_header(("Authorization", format!("Bearer {TOKEN}")))
}

fn new_harness(config: Config) -> TestHarness {
    harness(config)
}

#[actix_web::test]
async fn rendezvous_create_take_then_second_take_is_404() {
    let h = new_harness(Config::default());
    let app = app!(h);
    let never_created = handle(999);
    let handle = handle(1);

    let (status, body, _) = send!(app, post("/v1/rendezvous", &offer(&handle, 60), ip(1)));
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        body,
        json!({ "handle": handle, "expires_at_ms": TEST_START_MS + 60_000 })
    );

    let (status, body, _) = send!(app, post("/v1/rendezvous", &offer(&handle, 60), ip(1)));
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::CONFLICT, &json!("handle_exists"))
    );

    let uri = format!("/v1/rendezvous/{handle}");
    let (status, body, _) = send!(app, get(&uri, ip(1)));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "handle": handle,
            "ciphertext_b64": crypto::b64_encode(b"opaque-offer"),
            "expires_at_ms": TEST_START_MS + 60_000,
        })
    );

    let (status, body, _) = send!(app, get(&uri, ip(1)));
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({ "error": "not_found" }));
    let (_, unknown, _) = send!(app, get(&format!("/v1/rendezvous/{never_created}"), ip(1)));
    assert_eq!(
        unknown, body,
        "consumed and never-existed are indistinguishable"
    );
}

#[actix_web::test]
async fn rendezvous_ttl_expires_with_manual_clock() {
    let h = new_harness(Config::default());
    let app = app!(h);
    let (soon, later) = (handle(1), handle(2));
    send!(app, post("/v1/rendezvous", &offer(&soon, 5), ip(1)));
    send!(app, post("/v1/rendezvous", &offer(&later, 600), ip(1)));
    assert_eq!(h.state.rendezvous.pending_count(h.clock.now_ms()), 2);

    h.clock.advance(4_999);
    let (status, _, _) = send!(app, get(&format!("/v1/rendezvous/{soon}"), ip(1)));
    assert_eq!(status, StatusCode::OK, "still live 1ms before expiry");

    let expired = handle(3);
    send!(app, post("/v1/rendezvous", &offer(&expired, 1), ip(1)));
    h.clock.advance(1_000);
    let (status, body, _) = send!(app, get(&format!("/v1/rendezvous/{expired}"), ip(1)));
    assert_eq!(
        (status, body),
        (StatusCode::NOT_FOUND, json!({ "error": "not_found" }))
    );

    h.clock.advance(600_000);
    let (status, _, _) = send!(app, get(&format!("/v1/rendezvous/{later}"), ip(1)));
    assert_eq!(status, StatusCode::NOT_FOUND, "ttl 600 expires too");
    assert_eq!(h.state.rendezvous.pending_count(h.clock.now_ms()), 0);

    let (status, _, _) = send!(app, post("/v1/rendezvous", &offer(&expired, 5), ip(2)));
    assert_eq!(
        status,
        StatusCode::CREATED,
        "an expired handle can be reused"
    );
}

#[actix_web::test]
async fn rendezvous_validation_bounds() {
    let h = new_harness(Config::default());
    let app = app!(h);
    macro_rules! bad {
        ($body:expr) => {
            send!(app, post("/v1/rendezvous", &$body, ip(1)))
        };
    }

    let (status, body, _) = bad!(offer(&handle(1), 601));
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_ttl"))
    );
    let (_, body, _) = bad!(offer(&handle(1), 0));
    assert_eq!(body["error"], "invalid_ttl");
    let (_, body, _) = bad!(offer("short", 10));
    assert_eq!(body["error"], "invalid_handle");
    let (_, body, _) = bad!(json!({ "handle": handle(1), "ciphertext_b64": "", "ttl_secs": 10 }));
    assert_eq!(body["error"], "invalid_ciphertext");
    let (_, body, _) =
        bad!(json!({ "handle": handle(1), "ciphertext_b64": "AQ==", "ttl_secs": 10 }));
    assert_eq!(
        body["error"], "invalid_ciphertext",
        "padded base64 is rejected"
    );
    let too_big = crypto::b64_encode(&vec![0u8; 16_385]);
    let (_, body, _) =
        bad!(json!({ "handle": handle(1), "ciphertext_b64": too_big, "ttl_secs": 10 }));
    assert_eq!(body["error"], "invalid_ciphertext");

    let max = crypto::b64_encode(&vec![7u8; 16_384]);
    let (status, _, _) =
        bad!(json!({ "handle": handle(1), "ciphertext_b64": max, "ttl_secs": 600 }));
    assert_eq!(
        status,
        StatusCode::CREATED,
        "boundaries 16384 bytes and ttl 600 are allowed"
    );
}

#[actix_web::test]
async fn rendezvous_capacity_is_bounded() {
    let h = new_harness(Config {
        rendezvous_max: 2,
        ..Config::default()
    });
    let app = app!(h);
    for n in 1..=2 {
        let (status, _, _) = send!(app, post("/v1/rendezvous", &offer(&handle(n), 60), ip(1)));
        assert_eq!(status, StatusCode::CREATED);
    }
    let (status, body, _) = send!(app, post("/v1/rendezvous", &offer(&handle(3), 60), ip(1)));
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::SERVICE_UNAVAILABLE, &json!("capacity"))
    );
}

#[actix_web::test]
async fn lockout_after_five_misses_then_escalates_and_decays() {
    let h = new_harness(Config::default());
    let app = app!(h);
    let miss = |n: u32| get(&format!("/v1/rendezvous/{}", handle(1000 + n)), ip(1));
    assert_eq!(MISS_THRESHOLD, 5);

    for round in 1..=3u32 {
        let lockout_secs = 1u64 << (round - 1);
        for n in 0..5 {
            let (status, _, retry) = send!(app, miss(n));
            assert_eq!(status, StatusCode::NOT_FOUND, "round {round} miss {n}");
            assert!(retry.is_none());
        }
        let (status, body, retry) = send!(app, miss(9));
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "round {round}");
        assert_eq!(body, json!({ "error": "rate_limited" }));
        assert_eq!(
            retry.as_deref(),
            Some(lockout_secs.to_string().as_str()),
            "round {round}"
        );

        let (status, _, _) = send!(app, post("/v1/rendezvous", &offer(&handle(5), 60), ip(1)));
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "POST is locked out too"
        );
        let (status, _, _) = send!(app, miss(9).peer_addr(ip(2)));
        assert_eq!(status, StatusCode::NOT_FOUND, "other IPs are unaffected");

        h.clock.advance(lockout_secs * 1000 - 1);
        let (status, _, retry) = send!(app, miss(9));
        assert_eq!(
            (status, retry.as_deref()),
            (StatusCode::TOO_MANY_REQUESTS, Some("1"))
        );
        h.clock.advance(1);
    }
    assert!(
        h.state
            .metrics
            .get(coordination_server::metrics::Counter::RendezvousLockouts)
            >= 3
    );
    let (_, text, _) = send!(app, get("/metrics", ip(3)));
    let text = text.as_str().unwrap();
    assert!(
        text.contains("akort_coord_rendezvous_lockouts_total 3"),
        "{text}"
    );

    h.clock.advance(3_600_000);
    for n in 0..5 {
        send!(app, miss(n));
    }
    let (_, _, retry) = send!(app, miss(9));
    assert_eq!(
        retry.as_deref(),
        Some("1"),
        "lockout count decays after an hour clean"
    );
}

#[actix_web::test]
async fn token_bucket_limits_to_thirty_requests_a_minute() {
    let h = new_harness(Config::default());
    let app = app!(h);
    for n in 0..BUCKET_CAPACITY {
        let (status, _, _) = send!(app, post("/v1/rendezvous", &offer(&handle(n), 60), ip(1)));
        assert_eq!(status, StatusCode::CREATED, "request {n}");
    }
    let (status, body, retry) = send!(app, post("/v1/rendezvous", &offer(&handle(500), 60), ip(1)));
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body["error"], "rate_limited");
    assert_eq!(retry.as_deref(), Some("2"));
    let (status, _, _) = send!(app, post("/v1/rendezvous", &offer(&handle(501), 60), ip(2)));
    assert_eq!(status, StatusCode::CREATED, "buckets are per IP");
    h.clock.advance(2_000);
    let (status, _, _) = send!(app, post("/v1/rendezvous", &offer(&handle(502), 60), ip(1)));
    assert_eq!(status, StatusCode::CREATED, "refilled");
}

#[actix_web::test]
async fn forwarded_for_is_ignored_unless_proxy_is_trusted() {
    for (trust, expect_limited) in [(false, true), (true, false)] {
        let h = new_harness(Config {
            trust_proxy: trust,
            ..Config::default()
        });
        let app = app!(h);
        let mut limited = false;
        for n in 0..=BUCKET_CAPACITY {
            let spoofed = format!("203.0.113.{}", n + 1);
            let (status, _, _) = send!(
                app,
                post("/v1/rendezvous", &offer(&handle(n), 60), ip(1))
                    .insert_header(("X-Forwarded-For", spoofed))
            );
            limited |= status == StatusCode::TOO_MANY_REQUESTS;
        }
        assert_eq!(limited, expect_limited, "trust_proxy={trust}");
    }
}

#[actix_web::test]
async fn revocation_post_verifies_dedupes_and_lists() {
    let h = new_harness(Config::default());
    let app = app!(h);
    let operator = signing_key(5);
    let nonce = crypto::b64_encode(b"nonce-0001");
    let first = revocation_json(&operator, "env_1", "dev_a", 3_000, &nonce);
    let (status, body, _) = send!(app, post("/v1/revocations", &first, ip(1)));
    assert_eq!(
        (status, body),
        (StatusCode::ACCEPTED, json!({ "accepted": true }))
    );

    let (status, body, _) = send!(app, post("/v1/revocations", &first, ip(1)));
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::CONFLICT, &json!("replay"))
    );

    let forger = signing_key(6);
    let mut forged = revocation_json(&forger, "env_1", "dev_b", 1_000, &crypto::b64_encode(b"n2"));
    let (status, body, _) = send!(
        app,
        post(
            "/v1/revocations",
            &{
                forged["operator_pub_b64"] = json!(pub_b64(&operator));
                forged.clone()
            },
            ip(1)
        )
    );
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &json!("bad_signature"))
    );

    for (field, value) in [
        ("device_id", json!("dev_other")),
        ("environment_id", json!("env_2")),
        ("issued_at_ms", json!(1)),
        ("nonce_b64", json!(crypto::b64_encode(b"swapped"))),
    ] {
        let mut tampered = revocation_json(
            &operator,
            "env_1",
            "dev_c",
            2_000,
            &crypto::b64_encode(b"n3"),
        );
        tampered[field] = value;
        let (status, body, _) = send!(app, post("/v1/revocations", &tampered, ip(1)));
        assert_eq!(
            (status, &body["error"]),
            (StatusCode::BAD_REQUEST, &json!("bad_signature")),
            "tampered {field}"
        );
    }

    let second = revocation_json(
        &operator,
        "env_1",
        "dev_c",
        1_000,
        &crypto::b64_encode(b"nonce-0002"),
    );
    let third = revocation_json(
        &operator,
        "env_1",
        "dev_d",
        2_000,
        &crypto::b64_encode(b"nonce-0003"),
    );
    let other_env = revocation_json(
        &operator,
        "env_2",
        "dev_e",
        500,
        &crypto::b64_encode(b"nonce-0004"),
    );
    for body in [&second, &third, &other_env] {
        let (status, _, _) = send!(app, post("/v1/revocations", body, ip(1)));
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    let (status, body, _) = send!(app, get("/v1/revocations/env_1", ip(1)));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["revocations"],
        json!([second, third, first]),
        "ascending by issued_at_ms, envelopes exactly as posted"
    );
    let (_, body, _) = send!(app, get("/v1/revocations/env_1?since_ms=2000", ip(1)));
    assert_eq!(
        body["revocations"],
        json!([third, first]),
        "since_ms is inclusive"
    );
    let (_, body, _) = send!(app, get("/v1/revocations/env_1?since_ms=3001", ip(1)));
    assert_eq!(body["revocations"], json!([]));
    let (_, body, _) = send!(app, get("/v1/revocations/never_seen", ip(1)));
    assert_eq!(body, json!({ "revocations": [] }));
    let (status, body, _) = send!(app, get("/v1/revocations/bad%20id", ip(1)));
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_id"))
    );
    let (status, _, _) = send!(app, get("/v1/revocations/env_1?since_ms=abc", ip(1)));
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[actix_web::test]
async fn push_mutations_are_op_bound_monotonic_and_keep_the_pin() {
    let h = new_harness(Config::default());
    let app = app!(h);
    let first = signing_key(1);
    let intruder = signing_key(2);
    let t = |n: u64| TEST_START_MS + n;
    let put = |key: &_, token: &str, at: u64| {
        TestRequest::put()
            .uri("/v1/push/registrations")
            .set_json(mutation_json(
                PushOp::Register,
                key,
                "env_1",
                token,
                PrivacyMode::Typed,
                at,
            ))
    };
    let delete = |key: &_, token: &str, at: u64| {
        TestRequest::delete()
            .uri("/v1/push/registrations")
            .set_json(mutation_json(
                PushOp::Unregister,
                key,
                "env_1",
                token,
                PrivacyMode::Typed,
                at,
            ))
    };
    let error = |body: &Value| body["error"].as_str().unwrap_or_default().to_owned();

    let (status, body, _) = send!(app, put(&first, "tok_a", t(1)));
    assert_eq!(
        (status, body),
        (
            StatusCode::OK,
            json!({ "environment_id": "env_1", "privacy_mode": "typed", "registrations": 1 })
        )
    );

    let register_signed = TestRequest::delete()
        .uri("/v1/push/registrations")
        .set_json(mutation_json(
            PushOp::Register,
            &first,
            "env_1",
            "tok_a",
            PrivacyMode::Typed,
            t(2),
        ));
    let (status, body, _) = send!(app, register_signed);
    assert_eq!(
        (status, error(&body)),
        (StatusCode::BAD_REQUEST, "bad_signature".into())
    );
    let unregister_signed =
        TestRequest::put()
            .uri("/v1/push/registrations")
            .set_json(mutation_json(
                PushOp::Unregister,
                &first,
                "env_1",
                "tok_a",
                PrivacyMode::Typed,
                t(2),
            ));
    let (status, body, _) = send!(app, unregister_signed);
    assert_eq!(
        (status, error(&body)),
        (StatusCode::BAD_REQUEST, "bad_signature".into())
    );

    let (status, body, _) = send!(app, put(&intruder, "tok_b", t(2)));
    assert_eq!(
        (status, error(&body)),
        (StatusCode::CONFLICT, "sender_mismatch".into())
    );
    let (status, body, _) = send!(app, delete(&intruder, "tok_a", t(2)));
    assert_eq!(
        (status, error(&body)),
        (StatusCode::CONFLICT, "sender_mismatch".into())
    );

    let (_, body, _) = send!(app, put(&first, "tok_b", t(2)));
    assert_eq!(body["registrations"], 2);
    let (_, body, _) = send!(app, put(&first, "tok_z", t(1)));
    assert_eq!(
        body["registrations"], 3,
        "ordering is per token, not per environment"
    );
    let (_, body, _) = send!(app, delete(&first, "tok_z", t(2)));
    assert_eq!(body["registrations"], 2);
    let (_, body, _) = send!(app, delete(&first, "tok_a", t(3)));
    assert_eq!(body["registrations"], 1);
    let (_, body, _) = send!(app, delete(&first, "tok_b", t(4)));
    assert_eq!(body["registrations"], 0);

    let (status, body, _) = send!(app, put(&intruder, "tok_c", t(5)));
    assert_eq!(
        (status, error(&body)),
        (StatusCode::CONFLICT, "sender_mismatch".into()),
        "the pin survives deleting the last token"
    );
    let (status, _, _) = send!(app, put(&first, "tok_c", t(6)));
    assert_eq!(
        status,
        StatusCode::OK,
        "the pinned sender can register again"
    );

    for at in [t(6), t(5)] {
        let (status, body, _) = send!(app, put(&first, "tok_c", at));
        assert_eq!(
            (status, error(&body)),
            (StatusCode::CONFLICT, "stale_mutation".into()),
            "put at {at}"
        );
    }
    let (status, body, _) = send!(app, delete(&first, "tok_c", t(6)));
    assert_eq!(
        (status, error(&body)),
        (StatusCode::CONFLICT, "stale_mutation".into()),
        "delete at the last issued_at"
    );
    let (status, _, _) = send!(app, put(&first, "tok_c", t(7)));
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = send!(app, delete(&first, "tok_c", t(8)));
    assert_eq!(status, StatusCode::OK);
    for at in [t(8), t(7)] {
        let (status, body, _) = send!(app, put(&first, "tok_c", at));
        assert_eq!(
            (status, error(&body)),
            (StatusCode::CONFLICT, "stale_mutation".into()),
            "a tombstone blocks replaying an older register ({at})"
        );
    }
    let (status, _, _) = send!(app, put(&first, "tok_c", t(9)));
    assert_eq!(status, StatusCode::OK);

    let mut forged = mutation_json(
        PushOp::Register,
        &first,
        "env_9",
        "tok",
        PrivacyMode::Typed,
        t(1),
    );
    forged["privacy_mode"] = json!("generic");
    let (status, body, _) = send!(
        app,
        TestRequest::put()
            .uri("/v1/push/registrations")
            .set_json(forged)
    );
    assert_eq!(
        (status, error(&body)),
        (StatusCode::BAD_REQUEST, "bad_signature".into())
    );
}

#[actix_web::test]
async fn relay_v2_signature_binds_the_whole_routing_envelope() {
    let h = new_harness(Config::default());
    let app = app!(h);
    let key = signing_key(1);
    let id_a = node_id(&key);
    let id_b = node_id(&signing_key(2));
    let id_c = node_id(&signing_key(3));
    let ts = TEST_START_MS;
    let relay = |frame: &Value, sig: String| {
        TestRequest::post()
            .uri("/v1/relay")
            .insert_header(("X-Akort-Node-Pub", pub_b64(&key)))
            .insert_header(("X-Akort-Node-Sig", sig))
            .set_json(frame)
    };

    let data = data_frame(&id_a, &id_b, "s1", b"cipher", ts);
    assert_eq!(
        relay_sig(&key, &data),
        sign(
            &key,
            &crypto::relay_message_v2(&id_a, &id_b, "s1", None, ts, b"cipher")
        ),
        "data frames sign `-` as the signal kind"
    );
    let signal = signal_frame(&id_a, &id_b, "s1", "ice_offer", b"cipher", ts);
    assert_eq!(
        relay_sig(&key, &signal),
        sign(
            &key,
            &crypto::relay_message_v2(&id_a, &id_b, "s1", Some("ice_offer"), ts, b"cipher")
        )
    );

    let (status, body, _) = send!(app, relay(&data, relay_sig(&key, &data)));
    assert_eq!(
        (status, body),
        (StatusCode::ACCEPTED, json!({ "delivered": "queued" }))
    );
    let (status, _, _) = send!(app, relay(&signal, relay_sig(&key, &signal)));
    assert_eq!(status, StatusCode::ACCEPTED);

    let mut tampered: Vec<(&str, Value, String)> = Vec::new();
    let mut with = |label: &'static str, base: &Value, field: &str, value: Value| {
        let mut frame = base.clone();
        frame[field] = value;
        tampered.push((label, frame, relay_sig(&key, base)));
    };
    with("dest_id", &data, "dest_id", json!(id_c));
    with("session_id", &data, "session_id", json!("s2"));
    with("timestamp_ms", &data, "timestamp_ms", json!(ts + 1));
    with(
        "ciphertext",
        &data,
        "ciphertext_b64",
        json!(crypto::b64_encode(b"cipheR")),
    );
    with("signal dest_id", &signal, "dest_id", json!(id_c));
    with("signal kind", &signal, "kind", json!("ice_answer"));
    with(
        "signal kind to direct_upgraded",
        &signal,
        "kind",
        json!("direct_upgraded"),
    );
    for (label, frame, sig) in tampered {
        let (status, body, _) = send!(app, relay(&frame, sig));
        assert_eq!(
            (status, &body["error"]),
            (StatusCode::BAD_REQUEST, &json!("bad_signature")),
            "tampered {label}"
        );
    }

    let v1 = sign(
        &key,
        &format!(
            "akort-relay-v1\ns1\n{ts}\n{}",
            crypto::sha256_hex(b"cipher")
        ),
    );
    let (status, body, _) = send!(app, relay(&data, v1));
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &json!("bad_signature")),
        "v1 strings are dead"
    );
}

#[actix_web::test]
async fn wakeup_requires_valid_signature_known_env_and_fresh_nonce() {
    let h = new_harness(Config::default());
    let app = app!(h);
    let sender = signing_key(1);
    let nonce = "api-nonce-0000000001";
    let wake = |sig: String, kind: WakeKind, env: &str, nonce: &str| {
        TestRequest::post()
            .uri("/v1/wakeups")
            .insert_header(("X-Akort-Sig", sig))
            .set_json(wakeup_json(env, kind, nonce))
    };

    let sig = wakeup_sig(&sender, "env_1", WakeKind::NeedsYou, nonce);
    let (status, _, _) = send!(app, wake(sig.clone(), WakeKind::NeedsYou, "env_1", nonce));
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown env");

    send!(
        app,
        TestRequest::put()
            .uri("/v1/push/registrations")
            .set_json(registration_json(
                &sender,
                "env_1",
                "tok",
                PrivacyMode::Typed,
                TEST_START_MS
            ))
    );
    let other_sig = wakeup_sig(&signing_key(2), "env_1", WakeKind::NeedsYou, nonce);
    let (status, body, _) = send!(app, wake(other_sig, WakeKind::NeedsYou, "env_1", nonce));
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &json!("bad_signature"))
    );
    let (_, body, _) = send!(app, wake(sig.clone(), WakeKind::CiFailed, "env_1", nonce));
    assert_eq!(
        body["error"], "bad_signature",
        "wake_kind is covered by the signature"
    );
    let (status, body, _) = send!(
        app,
        TestRequest::post().uri("/v1/wakeups").set_json(wakeup_json(
            "env_1",
            WakeKind::NeedsYou,
            nonce
        ))
    );
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &json!("missing_signature"))
    );

    let (status, body, _) = send!(app, wake(sig.clone(), WakeKind::NeedsYou, "env_1", nonce));
    assert_eq!(
        (status, body),
        (StatusCode::ACCEPTED, json!({ "delivered": 1 }))
    );
    let (status, body, _) = send!(app, wake(sig.clone(), WakeKind::NeedsYou, "env_1", nonce));
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::CONFLICT, &json!("replay"))
    );

    h.clock.advance(600_000);
    let (status, _, _) = send!(app, wake(sig, WakeKind::NeedsYou, "env_1", nonce));
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "nonce cache expires after ten minutes"
    );

    let (status, body, _) = send!(
        app,
        wake(
            wakeup_sig(&sender, "env_1", WakeKind::Generic, "short"),
            WakeKind::Generic,
            "env_1",
            "short",
        )
    );
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::BAD_REQUEST, &json!("invalid_nonce"))
    );
}

#[actix_web::test]
async fn admin_routes_are_404_when_unset_401_without_token_and_200_with_it() {
    let paths = [
        (TestRequest::get(), "/v1/admin/overview"),
        (TestRequest::get(), "/v1/admin/environments"),
        (TestRequest::put(), "/v1/admin/wake-policy"),
    ];

    let off = new_harness(Config::default());
    let app = app!(off);
    for (method, path) in paths {
        let request = method
            .uri(path)
            .insert_header(("Authorization", format!("Bearer {TOKEN}")));
        let (status, body, _) = send!(app, request);
        assert_eq!(
            (status, body),
            (StatusCode::NOT_FOUND, json!({ "error": "not_found" })),
            "{path}"
        );
    }

    let on = new_harness(admin_config());
    let app = app!(on);
    let routes = [
        ("GET", "/v1/admin/overview"),
        ("GET", "/v1/admin/environments"),
        ("PUT", "/v1/admin/wake-policy"),
    ];
    let make = |method: &str, path: &str| {
        TestRequest::default()
            .method(method.parse().unwrap())
            .uri(path)
            .set_json(json!({ "mode": "typed" }))
    };
    for (method, path) in routes {
        for header in [
            None,
            Some("Bearer wrong"),
            Some("Basic cG9ydGFsLXRva2Vu"),
            Some(TOKEN),
            Some("Bearer "),
        ] {
            let mut request = make(method, path);
            if let Some(value) = header {
                request = request.insert_header(("Authorization", value));
            }
            let (status, body, _) = send!(app, request);
            assert_eq!(
                (status, body),
                (StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" })),
                "{method} {path} {header:?}"
            );
        }
    }

    let (status, body, _) = send!(app, bearer(get("/v1/admin/overview", ip(1))));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["zero_knowledge"], true);
    assert_eq!(body["wake_policy"], "typed");
    assert_eq!(body["connected_nodes"], 0);
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["counters"]["rendezvous_created"], 0);

    let (status, body, _) = send!(app, bearer(get("/v1/admin/environments", ip(1))));
    assert_eq!(
        (status, body),
        (StatusCode::OK, json!({ "environments": [] }))
    );

    let (status, body, _) = send!(
        app,
        bearer(
            TestRequest::put()
                .uri("/v1/admin/wake-policy")
                .set_json(json!({ "mode": "generic" }))
        )
    );
    assert_eq!(
        (status, body),
        (StatusCode::OK, json!({ "wake_policy": "generic" }))
    );
    let (_, body, _) = send!(app, bearer(get("/v1/admin/overview", ip(1))));
    assert_eq!(body["wake_policy"], "generic");
    let (status, _, _) = send!(
        app,
        bearer(
            TestRequest::put()
                .uri("/v1/admin/wake-policy")
                .set_json(json!({ "mode": "loud" }))
        )
    );
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[actix_web::test]
async fn admin_views_reflect_activity() {
    let h = new_harness(admin_config());
    let app = app!(h);
    let sender = signing_key(1);
    send!(app, post("/v1/rendezvous", &offer(&handle(1), 60), ip(1)));
    send!(app, get(&format!("/v1/rendezvous/{}", handle(1)), ip(1)));
    send!(app, post("/v1/rendezvous", &offer(&handle(2), 60), ip(1)));
    send!(
        app,
        TestRequest::put()
            .uri("/v1/push/registrations")
            .set_json(registration_json(
                &sender,
                "env_1",
                "tok",
                PrivacyMode::Generic,
                TEST_START_MS
            ))
    );
    send!(
        app,
        post(
            "/v1/revocations",
            &revocation_json(&sender, "env_1", "dev", 1, &crypto::b64_encode(b"n")),
            ip(1)
        )
    );

    let (_, body, _) = send!(app, bearer(get("/v1/admin/overview", ip(1))));
    assert_eq!(body["counters"]["rendezvous_created"], 2);
    assert_eq!(body["counters"]["rendezvous_consumed"], 1);
    assert_eq!(body["counters"]["rendezvous_pending"], 1);
    assert_eq!(body["counters"]["revocations"], 1);
    let (_, body, _) = send!(app, bearer(get("/v1/admin/environments", ip(1))));
    assert_eq!(
        body,
        json!({ "environments": [{
            "environment_id": "env_1",
            "privacy_mode": "generic",
            "push_registrations": 1,
            "revocations": 1,
            "nodes": [],
        }]})
    );
}

#[actix_web::test]
async fn health_ready_and_metrics() {
    let h = new_harness(Config::default());
    let app = app!(h);
    let (status, body, _) = send!(app, get("/healthz", ip(1)));
    assert_eq!((status, body), (StatusCode::OK, json!({ "status": "ok" })));
    let (status, body, _) = send!(app, get("/readyz", ip(1)));
    assert_eq!(
        (status, body),
        (StatusCode::OK, json!({ "status": "ready" }))
    );

    let clock = Arc::new(ManualClock::new(TEST_START_MS));
    let state = actix_web::web::Data::new(AppState::new(
        Config::default(),
        clock,
        Arc::new(ApnsSink::unconfigured()),
    ));
    let stub_app = test::init_service(build_app(state)).await;
    let (status, body, _) = send!(stub_app, get("/readyz", ip(1)));
    assert_eq!(
        (status, body),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "status": "not_ready" })
        )
    );
    let (status, _, _) = send!(stub_app, get("/healthz", ip(1)));
    assert_eq!(
        status,
        StatusCode::OK,
        "liveness does not depend on the sink"
    );

    send!(app, post("/v1/rendezvous", &offer(&handle(1), 60), ip(1)));
    let resp = test::call_service(&app, get("/metrics", ip(1)).to_request()).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let content_type = resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(content_type.starts_with("text/plain"), "{content_type}");
    let text = String::from_utf8(test::read_body(resp).await.to_vec()).unwrap();
    for name in [
        "akort_coord_rendezvous_created_total 1",
        "akort_coord_rendezvous_consumed_total 0",
        "akort_coord_rendezvous_lockouts_total 0",
        "akort_coord_rate_limited_total 0",
        "akort_coord_tunnel_frames_total 0",
        "akort_coord_tunnel_bytes_total 0",
        "akort_coord_tunnel_connections 0",
        "akort_coord_revocations_total 0",
    ] {
        assert!(text.contains(name), "missing {name} in {text}");
    }
    for kind in ["needs_you", "wave_done", "ci_failed", "generic"] {
        assert!(
            text.contains(&format!(
                "akort_coord_wakeups_total{{wake_kind=\"{kind}\"}} 0"
            )),
            "{kind}: {text}"
        );
    }
    assert!(!text.contains("handle_"), "no ids in labels or values");
}

#[actix_web::test]
async fn unknown_field_on_every_body_is_400_unknown_field() {
    let h = new_harness(admin_config());
    let app = app!(h);
    let operator = signing_key(1);
    let node = node_id(&operator);
    let mut cases: Vec<(&str, &str, Value)> = vec![
        ("POST", "/v1/rendezvous", offer(&handle(1), 60)),
        (
            "POST",
            "/v1/relay",
            data_frame(&node, &node, "s", b"x", TEST_START_MS),
        ),
        (
            "POST",
            "/v1/relay",
            signal_frame(&node, &node, "s", "ice_offer", b"x", TEST_START_MS),
        ),
        (
            "POST",
            "/v1/wakeups",
            wakeup_json("env_1", WakeKind::Generic, "unknown-nonce-00001"),
        ),
        (
            "POST",
            "/v1/revocations",
            revocation_json(&operator, "env_1", "dev", 1, &crypto::b64_encode(b"n")),
        ),
        (
            "PUT",
            "/v1/push/registrations",
            registration_json(&operator, "env_1", "t", PrivacyMode::Typed, TEST_START_MS),
        ),
        (
            "DELETE",
            "/v1/push/registrations",
            registration_json(&operator, "env_1", "t", PrivacyMode::Typed, TEST_START_MS),
        ),
        ("PUT", "/v1/admin/wake-policy", json!({ "mode": "typed" })),
    ];
    for (method, path, body) in cases.iter_mut() {
        body["title"] = json!("PROMPT: refactor auth");
        let request = bearer(
            TestRequest::default()
                .method((*method).parse().unwrap())
                .uri(path)
                .peer_addr(ip(1))
                .set_json(&*body),
        );
        let (status, resp, _) = send!(app, request);
        assert_eq!(
            (status, resp),
            (StatusCode::BAD_REQUEST, json!({ "error": "unknown_field" })),
            "{method} {path}"
        );
    }
    assert!(h.sink.deliveries().is_empty());
}

#[actix_web::test]
async fn revocations_are_isolated_per_signer() {
    use coordination_server::revocation::{MAX_PER_SIGNER, MAX_SIGNERS_PER_ENVIRONMENT};

    let h = new_harness(Config::default());
    let app = app!(h);
    let genuine_key = signing_key(5);
    let foreign_key = signing_key(6);
    let nonce = |n: usize| crypto::b64_encode(format!("nonce-{n:08}").as_bytes());

    let genuine = revocation_json(&genuine_key, "env_1", "dev_real", 10, &nonce(0));
    let (status, _, _) = send!(app, post("/v1/revocations", &genuine, ip(1)));
    assert_eq!(status, StatusCode::ACCEPTED);

    let flood = MAX_PER_SIGNER + 44;
    for n in 0..flood {
        let env = revocation_json(
            &foreign_key,
            "env_1",
            "dev_x",
            100 + n as u64,
            &nonce(1000 + n),
        );
        // Spread across source IPs so the shared per-IP bucket is not the thing under test.
        let source = ip(2 + (n / 25) as u8);
        let (status, _, _) = send!(app, post("/v1/revocations", &env, source));
        assert_eq!(status, StatusCode::ACCEPTED, "flood {n}");
    }

    let operator = |key: &_| format!("/v1/revocations/env_1?operator_pub_b64={}", pub_b64(key));
    let (_, body, _) = send!(app, get(&operator(&genuine_key), ip(1)));
    assert_eq!(
        body["revocations"],
        json!([genuine]),
        "a foreign flood cannot evict the genuine envelope"
    );
    let (_, body, _) = send!(app, get(&operator(&foreign_key), ip(1)));
    let foreign = body["revocations"].as_array().unwrap();
    assert_eq!(foreign.len(), MAX_PER_SIGNER);
    assert_eq!(
        foreign[0]["issued_at_ms"],
        100 + 44,
        "the foreign signer's oldest were evicted"
    );
    let (_, body, _) = send!(app, get(&operator(&signing_key(7)), ip(1)));
    assert_eq!(
        body["revocations"],
        json!([]),
        "an unknown signer filter is empty"
    );
    let (_, body, _) = send!(app, get("/v1/revocations/env_1", ip(1)));
    assert_eq!(
        body["revocations"].as_array().unwrap().len(),
        MAX_PER_SIGNER + 1,
        "no filter returns every signer"
    );
    let (_, body, _) = send!(
        app,
        get(&format!("{}&since_ms=11", operator(&genuine_key)), ip(1))
    );
    assert_eq!(
        body["revocations"],
        json!([]),
        "operator and since_ms filters combine"
    );

    let evicted = revocation_json(&foreign_key, "env_1", "dev_x", 100, &nonce(1000));
    let (status, body, _) = send!(app, post("/v1/revocations", &evicted, ip(1)));
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::CONFLICT, &json!("replay")),
        "replaying an evicted envelope is still a replay"
    );

    for seed in 100..(100 + MAX_SIGNERS_PER_ENVIRONMENT as u8 - 2) {
        let env = revocation_json(&signing_key(seed), "env_1", "dev", 1, &nonce(seed as usize));
        let (status, _, _) = send!(app, post("/v1/revocations", &env, ip(1)));
        assert_eq!(status, StatusCode::ACCEPTED, "signer {seed}");
    }
    let extra = revocation_json(&signing_key(200), "env_1", "dev", 1, &nonce(1));
    let (status, body, _) = send!(app, post("/v1/revocations", &extra, ip(1)));
    assert_eq!(
        (status, &body["error"]),
        (StatusCode::SERVICE_UNAVAILABLE, &json!("capacity"))
    );
    let (_, body, _) = send!(app, get(&operator(&genuine_key), ip(1)));
    assert_eq!(
        body["revocations"],
        json!([genuine]),
        "a full signer table never evicts an existing signer"
    );
    let again = revocation_json(&genuine_key, "env_1", "dev_two", 20, &nonce(77));
    let (status, _, _) = send!(app, post("/v1/revocations", &again, ip(1)));
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "existing signers keep posting"
    );
}

macro_rules! allow_origin {
    ($app:expr, $req:expr) => {{
        let header = actix_web::http::header::ACCESS_CONTROL_ALLOW_ORIGIN;
        match test::try_call_service(&$app, $req.to_request()).await {
            Ok(resp) => (
                resp.status(),
                resp.headers()
                    .get(&header)
                    .map(|v| v.to_str().unwrap().to_owned()),
            ),
            Err(err) => {
                let resp = err.error_response();
                (
                    resp.status(),
                    resp.headers()
                        .get(&header)
                        .map(|v| v.to_str().unwrap().to_owned()),
                )
            }
        }
    }};
}

#[actix_web::test]
async fn revocation_routes_follow_the_portal_origin_allowlist() {
    const ALLOWED: &str = "https://portal.example";
    const DENIED: &str = "https://evil.example";
    let h = new_harness(Config {
        portal_origins: vec![ALLOWED.to_owned()],
        ..Config::default()
    });
    let app = app!(h);
    let (env_key, operator) = (signing_key(4), signing_key(5));
    let ns = node_id(&env_key);
    let revocations = format!("/v2/ns/{ns}/revocations");
    let signers = format!("/v2/ns/{ns}/signers");
    let enroll_nonce = crypto::b64_encode(b"n-enroll");
    let enrollment = json!({
        "env_pub_b64": pub_b64(&env_key),
        "operator_pub_b64": pub_b64(&operator),
        "issued_at_ms": TEST_START_MS,
        "nonce_b64": enroll_nonce,
        "sig_b64": sign(
            &env_key,
            &crypto::enroll_message_v2(&ns, &pub_b64(&operator), TEST_START_MS, &enroll_nonce),
        ),
    });
    let enroll = post(&signers, &enrollment, ip(1)).insert_header(("Origin", ALLOWED));
    let (status, origin) = allow_origin!(app, enroll);
    assert_eq!((status, origin), (StatusCode::OK, None));

    let preflight = |origin: &str, method: &str, path: &str| {
        TestRequest::default()
            .method(actix_web::http::Method::OPTIONS)
            .uri(path)
            .insert_header(("Origin", origin.to_owned()))
            .insert_header(("Access-Control-Request-Method", method.to_owned()))
            .insert_header(("Access-Control-Request-Headers", "content-type"))
    };
    let (status, origin) = allow_origin!(app, preflight(ALLOWED, "POST", &revocations));
    assert!(status.is_success(), "preflight: {status}");
    assert_eq!(origin.as_deref(), Some(ALLOWED));
    for (origin, method, path) in [
        (DENIED, "POST", &revocations),
        (ALLOWED, "GET", &revocations),
        (ALLOWED, "POST", &signers),
    ] {
        let (status, granted) = allow_origin!(app, preflight(origin, method, path));
        assert!(!status.is_success(), "{origin} {method} {path}: {status}");
        assert_eq!(granted, None, "{origin} {method} {path}");
    }

    let post_with = |origin: &str, nonce: &[u8]| {
        let nonce = crypto::b64_encode(nonce);
        let message = crypto::revocation_message_v2(&ns, "env_1", "dev", 1, &nonce);
        let envelope = json!({
            "environment_id": "env_1",
            "device_id": "dev",
            "operator_pub_b64": pub_b64(&operator),
            "issued_at_ms": 1,
            "nonce_b64": nonce,
            "signature_b64": sign(&operator, &message),
        });
        post(&revocations, &envelope, ip(1)).insert_header(("Origin", origin.to_owned()))
    };
    let (status, origin) = allow_origin!(app, post_with(ALLOWED, b"n-allowed"));
    assert_eq!(
        (status, origin.as_deref()),
        (StatusCode::ACCEPTED, Some(ALLOWED))
    );
    let (status, origin) = allow_origin!(app, post_with(DENIED, b"n-denied"));
    assert_eq!(
        origin, None,
        "no CORS grant for {status}; the browser enforces it"
    );

    for path in [
        "/healthz",
        "/metrics",
        "/v1/rendezvous/hhhhhhhhhhhhhhhhhhhhhh",
    ] {
        let request = TestRequest::get()
            .uri(path)
            .insert_header(("Origin", ALLOWED));
        let (_, origin) = allow_origin!(app, request);
        assert_eq!(origin, None, "{path} sends no CORS headers");
    }
}

#[actix_web::test]
async fn every_rendezvous_response_is_no_store() {
    let h = new_harness(Config::default());
    let app = app!(h);
    macro_rules! status_and_cache {
        ($req:expr) => {{
            let resp = test::call_service(&app, $req.to_request()).await;
            (
                resp.status(),
                resp.headers()
                    .get("cache-control")
                    .map(|v| v.to_str().unwrap().to_owned()),
            )
        }};
    }
    let no_store = Some("no-store".to_owned());
    let id = handle(1);

    let (status, cache) = status_and_cache!(post("/v1/rendezvous", &offer(&id, 60), ip(1)));
    assert_eq!((status, cache), (StatusCode::CREATED, no_store.clone()));
    let (status, cache) = status_and_cache!(post("/v1/rendezvous", &offer(&id, 60), ip(1)));
    assert_eq!((status, cache), (StatusCode::CONFLICT, no_store.clone()));
    let (status, cache) = status_and_cache!(post("/v1/rendezvous", &offer(&id, 601), ip(1)));
    assert_eq!((status, cache), (StatusCode::BAD_REQUEST, no_store.clone()));
    let (status, cache) = status_and_cache!(get(&format!("/v1/rendezvous/{id}"), ip(1)));
    assert_eq!(
        (status, cache),
        (StatusCode::OK, no_store.clone()),
        "take 200"
    );
    let (status, cache) = status_and_cache!(get(&format!("/v1/rendezvous/{id}"), ip(1)));
    assert_eq!(
        (status, cache),
        (StatusCode::NOT_FOUND, no_store.clone()),
        "miss 404"
    );
    for n in 0..4 {
        send!(
            app,
            get(&format!("/v1/rendezvous/{}", handle(50 + n)), ip(1))
        );
    }
    let (status, cache) = status_and_cache!(get(&format!("/v1/rendezvous/{}", handle(60)), ip(1)));
    assert_eq!(
        (status, cache),
        (StatusCode::TOO_MANY_REQUESTS, no_store),
        "lockout 429"
    );
    let (_, cache) = status_and_cache!(get("/healthz", ip(2)));
    assert_eq!(cache, None, "only rendezvous responses are marked");
}

#[actix_web::test]
async fn readyz_follows_the_configured_sink() {
    use coordination_server::config::PushSinkKind;
    use coordination_server::push::sink_for_config;

    for (kind, expected) in [
        (PushSinkKind::Memory, StatusCode::OK),
        (PushSinkKind::Apns, StatusCode::SERVICE_UNAVAILABLE),
        (PushSinkKind::Fcm, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let config = Config {
            push_sink: kind,
            ..Config::default()
        };
        let sink = sink_for_config(&config);
        let state = actix_web::web::Data::new(AppState::new(
            config,
            Arc::new(ManualClock::new(TEST_START_MS)),
            sink,
        ));
        let app = test::init_service(build_app(state)).await;
        let (status, body, _) = send!(app, get("/readyz", ip(1)));
        let status_text = if expected == StatusCode::OK {
            "ready"
        } else {
            "not_ready"
        };
        assert_eq!(
            (status, body),
            (expected, json!({ "status": status_text })),
            "{kind:?}"
        );
    }
}
