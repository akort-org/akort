//! Operator portal API: bearer-gated, read-only views plus the server wake policy.

use std::collections::BTreeMap;

use actix_web::http::header;
use actix_web::{HttpRequest, HttpResponse, web};

use crate::crypto;
use crate::error::ApiError;
use crate::metrics::Counter;
use crate::read_body;
use crate::state::AppState;
use crate::wire::{
    AdminCounters, AdminEnvironment, AdminEnvironmentsResponse, AdminOverview, WakePolicyRequest,
    WakePolicyResponse, parse_json,
};

const MAX_BODY_BYTES: usize = 1024;

/// 404 when `COORD_ADMIN_TOKEN` is unset, 401 on a missing/wrong bearer (constant-time compare).
pub fn authorize(state: &AppState, req: &HttpRequest) -> Result<(), ApiError> {
    let expected = state
        .config
        .admin_token
        .as_deref()
        .ok_or(ApiError::NotFound)?;
    let presented = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(ApiError::Unauthorized)?;
    // Hash first so the compare is fixed-length and leaks nothing about the token length.
    let matches = crypto::constant_time_eq(
        crypto::sha256_hex(presented.as_bytes()).as_bytes(),
        crypto::sha256_hex(expected.as_bytes()).as_bytes(),
    );
    if matches {
        Ok(())
    } else {
        Err(ApiError::Unauthorized)
    }
}

/// `GET /v1/admin/overview` → 200 `AdminOverview`.
pub async fn overview(
    state: web::Data<AppState>,
    req: HttpRequest,
) -> Result<HttpResponse, ApiError> {
    authorize(&state, &req)?;
    let metrics = &state.metrics;
    let rendezvous_pending =
        u64::try_from(state.rendezvous.pending_count(state.now_ms())).unwrap_or(u64::MAX);
    Ok(HttpResponse::Ok().json(AdminOverview {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        uptime_secs: state.uptime_secs(),
        zero_knowledge: true,
        wake_policy: state.wake_policy(),
        counters: AdminCounters {
            rendezvous_created: metrics.get(Counter::RendezvousCreated),
            rendezvous_consumed: metrics.get(Counter::RendezvousConsumed),
            rendezvous_pending,
            lockouts: metrics.get(Counter::RendezvousLockouts),
            tunnel_frames: metrics.get(Counter::TunnelFrames),
            tunnel_bytes: metrics.get(Counter::TunnelBytes),
            wakeups: metrics.wakeups_total(),
            revocations: metrics.get(Counter::Revocations),
        },
        connected_nodes: state.tunnel.connected_nodes(),
    }))
}

fn environment_entry(
    by_env: &mut BTreeMap<String, AdminEnvironment>,
    id: String,
) -> &mut AdminEnvironment {
    by_env
        .entry(id.clone())
        .or_insert_with(|| AdminEnvironment {
            environment_id: id,
            privacy_mode: None,
            push_registrations: 0,
            revocations: 0,
            nodes: Vec::new(),
        })
}

/// `GET /v1/admin/environments` → 200 `AdminEnvironmentsResponse`.
pub async fn environments(
    state: web::Data<AppState>,
    req: HttpRequest,
) -> Result<HttpResponse, ApiError> {
    authorize(&state, &req)?;
    let mut by_env: BTreeMap<String, AdminEnvironment> = BTreeMap::new();
    for (id, summary) in state.push.environment_summaries() {
        let env = environment_entry(&mut by_env, id);
        env.privacy_mode = Some(summary.privacy_mode);
        env.push_registrations = summary.registrations;
    }
    for (id, nodes) in state.tunnel.nodes_by_environment(state.now_ms()) {
        environment_entry(&mut by_env, id).nodes = nodes;
    }
    for (id, count) in state.revocations.counts_by_environment(state.now_ms()) {
        environment_entry(&mut by_env, id).revocations += count;
    }
    for (id, count) in state.revocations.ns_counts_by_environment(state.now_ms()) {
        environment_entry(&mut by_env, id).revocations += count;
    }
    Ok(HttpResponse::Ok().json(AdminEnvironmentsResponse {
        environments: by_env.into_values().collect(),
    }))
}

/// `PUT /v1/admin/wake-policy`. The body is read only after the bearer check passes.
pub async fn set_wake_policy(
    state: web::Data<AppState>,
    req: HttpRequest,
    payload: web::Payload,
) -> Result<HttpResponse, ApiError> {
    authorize(&state, &req)?;
    let body = read_body(payload, MAX_BODY_BYTES).await?;
    let request: WakePolicyRequest = parse_json(&body)?;
    state.set_wake_policy(request.mode);
    Ok(HttpResponse::Ok().json(WakePolicyResponse {
        wake_policy: state.wake_policy(),
    }))
}

#[cfg(test)]
mod tests {
    use actix_web::http::StatusCode;
    use actix_web::test;
    use ed25519_dalek::{Signer, SigningKey};

    use super::*;
    use crate::build_app;
    use crate::config::Config;
    use crate::testing::{TestHarness, harness};
    use crate::wire::{PrivacyMode, RevocationEnvelope};

    const TOKEN: &str = "s3cret-token";

    fn with_token() -> TestHarness {
        harness(Config {
            admin_token: Some(TOKEN.into()),
            ..Config::default()
        })
    }

    async fn call(
        h: &TestHarness,
        req: test::TestRequest,
        auth: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let app = test::init_service(build_app(h.state.clone())).await;
        let req = match auth {
            Some(value) => req.insert_header((header::AUTHORIZATION, value)),
            None => req,
        };
        let resp = test::call_service(&app, req.to_request()).await;
        let status = resp.status();
        (status, test::read_body_json(resp).await)
    }

    fn routes() -> [(&'static str, test::TestRequest); 3] {
        [
            (
                "overview",
                test::TestRequest::get().uri("/v1/admin/overview"),
            ),
            (
                "environments",
                test::TestRequest::get().uri("/v1/admin/environments"),
            ),
            (
                "wake-policy",
                test::TestRequest::put()
                    .uri("/v1/admin/wake-policy")
                    .set_json(serde_json::json!({"mode": "generic"})),
            ),
        ]
    }

    #[actix_web::test]
    async fn every_admin_route_is_404_without_a_configured_token() {
        let h = harness(Config::default());
        for (name, req) in routes() {
            let (status, body) = call(&h, req, Some("Bearer anything")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{name}");
            assert_eq!(body, serde_json::json!({"error": "not_found"}));
        }
        assert_eq!(h.state.wake_policy(), PrivacyMode::Typed);
    }

    #[actix_web::test]
    async fn every_admin_route_is_401_on_missing_or_wrong_bearer() {
        let h = with_token();
        let wrong = [
            None,
            Some("Bearer wrong"),
            Some("Bearer "),
            Some(TOKEN),
            Some("Basic s3cret-token"),
            Some("Bearer s3cret-token-extra"),
        ];
        for (name, _) in routes() {
            for auth in wrong {
                let req = routes().into_iter().find(|(n, _)| *n == name).unwrap().1;
                let (status, body) = call(&h, req, auth).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{name} {auth:?}");
                assert_eq!(body, serde_json::json!({"error": "unauthorized"}));
            }
        }
        assert_eq!(h.state.wake_policy(), PrivacyMode::Typed);
    }

    #[actix_web::test]
    async fn overview_reports_counters_and_policy() {
        let h = with_token();
        h.state.metrics.inc(Counter::RendezvousCreated);
        h.state.metrics.add(Counter::TunnelBytes, 42);
        h.state
            .metrics
            .record_wakeup(crate::wire::WakeKind::Generic);
        h.clock.advance(5_000);
        let auth = format!("Bearer {TOKEN}");
        let (status, body) = call(
            &h,
            test::TestRequest::get().uri("/v1/admin/overview"),
            Some(&auth),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "uptime_secs": 5,
                "zero_knowledge": true,
                "wake_policy": "typed",
                "counters": {
                    "rendezvous_created": 1,
                    "rendezvous_consumed": 0,
                    "rendezvous_pending": 0,
                    "lockouts": 0,
                    "tunnel_frames": 0,
                    "tunnel_bytes": 42,
                    "wakeups": 1,
                    "revocations": 0
                },
                "connected_nodes": 0
            })
        );
    }

    #[actix_web::test]
    async fn wake_policy_round_trips_and_shows_in_overview() {
        let h = with_token();
        let auth = format!("Bearer {TOKEN}");
        let put = |mode: &str| {
            test::TestRequest::put()
                .uri("/v1/admin/wake-policy")
                .set_json(serde_json::json!({ "mode": mode }))
        };
        let (status, body) = call(&h, put("generic"), Some(&auth)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, serde_json::json!({"wake_policy": "generic"}));
        assert_eq!(h.state.wake_policy(), PrivacyMode::Generic);
        let (_, overview) = call(
            &h,
            test::TestRequest::get().uri("/v1/admin/overview"),
            Some(&auth),
        )
        .await;
        assert_eq!(overview["wake_policy"], "generic");
        let (_, body) = call(&h, put("typed"), Some(&auth)).await;
        assert_eq!(body, serde_json::json!({"wake_policy": "typed"}));
        assert_eq!(h.state.wake_policy(), PrivacyMode::Typed);
    }

    #[actix_web::test]
    async fn wake_policy_rejects_bad_bodies_after_auth() {
        let h = with_token();
        let auth = format!("Bearer {TOKEN}");
        let (status, body) = call(
            &h,
            test::TestRequest::put()
                .uri("/v1/admin/wake-policy")
                .set_payload(r#"{"mode":"loud"}"#),
            Some(&auth),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_body");
        let (status, body) = call(
            &h,
            test::TestRequest::put()
                .uri("/v1/admin/wake-policy")
                .set_payload(r#"{"mode":"typed","extra":1}"#),
            Some(&auth),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "unknown_field");
        assert_eq!(h.state.wake_policy(), PrivacyMode::Typed);
    }

    #[actix_web::test]
    async fn wake_policy_gates_auth_before_the_body_and_caps_it() {
        let h = with_token();
        let huge = || {
            test::TestRequest::put()
                .uri("/v1/admin/wake-policy")
                .set_payload(vec![b'x'; MAX_BODY_BYTES + 1])
        };
        let (status, body) = call(&h, huge(), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "unauthorized");
        let auth = format!("Bearer {TOKEN}");
        let (status, body) = call(&h, huge(), Some(&auth)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body["error"], "payload_too_large");
        assert_eq!(h.state.wake_policy(), PrivacyMode::Typed);
    }

    #[actix_web::test]
    async fn environments_merge_sources_by_id() {
        let h = with_token();
        let auth = format!("Bearer {TOKEN}");
        let (_, empty) = call(
            &h,
            test::TestRequest::get().uri("/v1/admin/environments"),
            Some(&auth),
        )
        .await;
        assert_eq!(empty, serde_json::json!({"environments": []}));

        let sk = SigningKey::from_bytes(&[5u8; 32]);
        for (env, nonce) in [("env-b", "AQ"), ("env-a", "Ag"), ("env-a", "Aw")] {
            let msg = crypto::revocation_message(env, "dev", 1, nonce);
            let envelope = RevocationEnvelope {
                environment_id: env.into(),
                device_id: "dev".into(),
                operator_pub_b64: crypto::b64_encode(sk.verifying_key().as_bytes()),
                issued_at_ms: 1,
                nonce_b64: nonce.into(),
                signature_b64: crypto::b64_encode(&sk.sign(msg.as_bytes()).to_bytes()),
            };
            let (status, _) = call(
                &h,
                test::TestRequest::post()
                    .uri("/v1/revocations")
                    .set_json(&envelope),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
        }
        let (status, body) = call(
            &h,
            test::TestRequest::get().uri("/v1/admin/environments"),
            Some(&auth),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            serde_json::json!({"environments": [
                {"environment_id": "env-a", "privacy_mode": null, "push_registrations": 0, "revocations": 2, "nodes": []},
                {"environment_id": "env-b", "privacy_mode": null, "push_registrations": 0, "revocations": 1, "nodes": []}
            ]})
        );
    }

    #[actix_web::test]
    async fn environments_count_live_v2_revocations_across_namespaces() {
        use crate::revocation::{REVOCATION_TTL_MS, SourceKey};

        let h = with_token();
        let auth = format!("Bearer {TOKEN}");
        let operator = SigningKey::from_bytes(&[5u8; 32]);
        let operator_pub = crypto::b64_encode(operator.verifying_key().as_bytes());
        for (seed, env, nonce) in [(1u8, "env-a", "AQ"), (2, "env-a", "Ag"), (2, "env-b", "Aw")] {
            let ns = crypto::namespace_of(&[seed; 32]);
            h.clock.advance(1);
            let now = h.state.now_ms();
            h.state
                .revocations
                .enroll(SourceKey::default(), &ns, &operator_pub, now, now)
                .unwrap();
            let msg = crypto::revocation_message_v2(&ns, env, "dev", 1, nonce);
            let envelope = RevocationEnvelope {
                environment_id: env.into(),
                device_id: "dev".into(),
                operator_pub_b64: operator_pub.clone(),
                issued_at_ms: 1,
                nonce_b64: nonce.into(),
                signature_b64: crypto::b64_encode(&operator.sign(msg.as_bytes()).to_bytes()),
            };
            let (status, _) = call(
                &h,
                test::TestRequest::post()
                    .uri(&format!("/v2/ns/{ns}/revocations"))
                    .set_json(&envelope),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
        }
        let list = || test::TestRequest::get().uri("/v1/admin/environments");
        let (_, body) = call(&h, list(), Some(&auth)).await;
        assert_eq!(
            body,
            serde_json::json!({"environments": [
                {"environment_id": "env-a", "privacy_mode": null, "push_registrations": 0, "revocations": 2, "nodes": []},
                {"environment_id": "env-b", "privacy_mode": null, "push_registrations": 0, "revocations": 1, "nodes": []}
            ]})
        );
        h.clock.advance(REVOCATION_TTL_MS);
        let (_, body) = call(&h, list(), Some(&auth)).await;
        assert_eq!(body, serde_json::json!({"environments": []}));
    }
}
