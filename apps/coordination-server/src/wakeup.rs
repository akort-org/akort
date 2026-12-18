//! Signed wakeup intake: verify against the pinned sender, dedupe nonces, fan out to the sink.

use std::collections::HashMap;
use std::sync::Mutex;

use actix_web::{HttpRequest, HttpResponse, web};
use futures_util::future::join_all;

use crate::crypto;
use crate::error::ApiError;
use crate::push::{PushError, WakeupPayload};
use crate::state::AppState;
use crate::wire::{PrivacyMode, WakeKind, WakeupRequest, WakeupResponse};

pub const NONCE_TTL_MS: u64 = 600_000;
pub const HEADER_SIG: &str = "X-Akort-Sig";
pub const MAX_NONCES_PER_ENV: usize = 256;
pub const MAX_NONCES_TOTAL: usize = 100_000;
const SWEEP_INTERVAL_MS: u64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonceCheck {
    Fresh,
    Replay,
    /// Per-environment or global cache is full of unexpired nonces.
    Full,
}

#[derive(Debug, Default)]
struct NonceInner {
    /// environment -> nonce -> expiry (ms).
    by_env: HashMap<String, HashMap<String, u64>>,
    total: usize,
    last_sweep_ms: u64,
}

impl NonceInner {
    fn sweep(&mut self, now_ms: u64) {
        let mut total = 0;
        self.by_env.retain(|_, nonces| {
            nonces.retain(|_, expires_at| *expires_at > now_ms);
            total += nonces.len();
            !nonces.is_empty()
        });
        self.total = total;
        self.last_sweep_ms = now_ms;
    }

    fn is_full(&self, environment_id: &str) -> bool {
        self.total >= MAX_NONCES_TOTAL
            || self
                .by_env
                .get(environment_id)
                .is_some_and(|nonces| nonces.len() >= MAX_NONCES_PER_ENV)
    }
}

#[derive(Debug, Default)]
pub struct WakeupNonces {
    inner: Mutex<NonceInner>,
}

impl WakeupNonces {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn responsive(&self) -> bool {
        crate::state::lock_healthy(&self.inner)
    }

    /// Records `(environment_id, nonce)` unless it was seen within `NONCE_TTL_MS`.
    /// Never evicts a live nonce, so a full cache rejects instead of reopening replays.
    pub fn check_and_insert(&self, environment_id: &str, nonce: &str, now_ms: u64) -> NonceCheck {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if now_ms.saturating_sub(inner.last_sweep_ms) >= SWEEP_INTERVAL_MS {
            inner.sweep(now_ms);
        }
        let live = inner
            .by_env
            .get(environment_id)
            .and_then(|nonces| nonces.get(nonce))
            .is_some_and(|expires_at| *expires_at > now_ms);
        if live {
            return NonceCheck::Replay;
        }
        if inner.is_full(environment_id) {
            inner.sweep(now_ms);
            if inner.is_full(environment_id) {
                return NonceCheck::Full;
            }
        }
        let replaced = inner
            .by_env
            .entry(environment_id.to_owned())
            .or_default()
            .insert(nonce.to_owned(), now_ms.saturating_add(NONCE_TTL_MS));
        if replaced.is_none() {
            inner.total += 1;
        }
        NonceCheck::Fresh
    }
}

/// Generic wins if the request, the environment, or the server policy asks for it.
pub fn effective_kind(
    requested: WakeKind,
    env_privacy: PrivacyMode,
    server_policy: PrivacyMode,
) -> WakeKind {
    if env_privacy == PrivacyMode::Generic || server_policy == PrivacyMode::Generic {
        WakeKind::Generic
    } else {
        requested
    }
}

/// `POST /v1/wakeups` → 202 `WakeupResponse`.
pub async fn post(
    state: web::Data<AppState>,
    req: HttpRequest,
    body: web::Json<WakeupRequest>,
) -> Result<HttpResponse, ApiError> {
    let body = body.into_inner();
    body.validate()?;
    let sig_b64 = req
        .headers()
        .get(HEADER_SIG)
        .and_then(|value| value.to_str().ok())
        .ok_or(ApiError::Validation("missing_signature"))?;
    let route = state
        .push
        .wake_route(&body.environment_id)
        .ok_or(ApiError::NotFound)?;
    let message = crypto::wakeup_message(&body.environment_id, body.wake_kind, &body.opaque_nonce);
    crypto::verify_ed25519(&route.sender_pub_b64, message.as_bytes(), sig_b64)?;
    // Only after the signature: forged requests must not burn a legitimate nonce.
    match state.wakeup_nonces.check_and_insert(
        &body.environment_id,
        &body.opaque_nonce,
        state.now_ms(),
    ) {
        NonceCheck::Fresh => {}
        NonceCheck::Replay => return Err(ApiError::Conflict("replay")),
        NonceCheck::Full => return Err(ApiError::Capacity),
    }

    let wake_kind = effective_kind(body.wake_kind, route.privacy_mode, state.wake_policy());
    let payload = WakeupPayload {
        environment_id: body.environment_id,
        wake_kind,
        opaque_nonce: body.opaque_nonce,
    };
    let results = join_all(
        route
            .targets
            .iter()
            .map(|target| state.push_sink.deliver(target, &payload)),
    )
    .await;
    let mut delivered = 0;
    for (target, result) in route.targets.iter().zip(results) {
        match result {
            Ok(()) => delivered += 1,
            Err(err) => {
                if err == PushError::InvalidToken {
                    state.push.prune_invalid_token(
                        &payload.environment_id,
                        &target.push_token,
                        state.now_ms(),
                    );
                }
                tracing::warn!(
                    environment_id = %payload.environment_id,
                    platform = target.platform.as_str(),
                    error_code = err.code(),
                    "push delivery failed"
                );
            }
        }
    }
    state.metrics.record_wakeup(wake_kind);
    Ok(HttpResponse::Accepted().json(WakeupResponse { delivered }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_app;
    use crate::config::Config;
    use crate::push::test_support::{
        registration_json, send, sign, signing_key, unregistration_json,
    };
    use crate::testing::{self, TEST_START_MS, TestHarness};
    use actix_web::http::StatusCode;
    use actix_web::test::{self, TestRequest};
    use ed25519_dalek::SigningKey;
    use serde_json::{Value, json};

    const ENV: &str = "env_1";
    const NONCE: &str = "nonce_nonce_nonce";

    fn registered(config: Config, mode: PrivacyMode, tokens: &[&str]) -> (TestHarness, SigningKey) {
        let h = testing::harness(config);
        let key = signing_key(1);
        for token in tokens {
            let req =
                serde_json::from_value(registration_json(&key, ENV, token, mode, TEST_START_MS))
                    .unwrap();
            h.state.push.register(&req, TEST_START_MS).unwrap();
        }
        (h, key)
    }

    fn wakeup_body(kind: WakeKind, nonce: &str) -> Value {
        json!({"environment_id": ENV, "wake_kind": kind.as_str(), "opaque_nonce": nonce})
    }

    fn post_wakeup(key: &SigningKey, kind: WakeKind, nonce: &str) -> TestRequest {
        let sig = sign(key, &crypto::wakeup_message(ENV, kind, nonce));
        TestRequest::post()
            .uri("/v1/wakeups")
            .insert_header((HEADER_SIG, sig))
            .set_json(wakeup_body(kind, nonce))
    }

    #[test]
    fn generic_from_any_source_wins() {
        use PrivacyMode::{Generic, Typed};
        assert_eq!(
            effective_kind(WakeKind::NeedsYou, Typed, Typed),
            WakeKind::NeedsYou
        );
        assert_eq!(
            effective_kind(WakeKind::Generic, Typed, Typed),
            WakeKind::Generic
        );
        assert_eq!(
            effective_kind(WakeKind::CiFailed, Generic, Typed),
            WakeKind::Generic
        );
        assert_eq!(
            effective_kind(WakeKind::WaveDone, Typed, Generic),
            WakeKind::Generic
        );
    }

    #[actix_web::test]
    async fn accepted_wakeup_delivers_exactly_three_keys_to_every_target() {
        let (h, key) = registered(Config::default(), PrivacyMode::Typed, &["tok_a", "tok_b"]);
        let app = test::init_service(build_app(h.state.clone())).await;

        let (status, body) = send!(app, post_wakeup(&key, WakeKind::NeedsYou, NONCE));
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body, json!({"delivered": 2}));

        let deliveries = h.sink.deliveries();
        let mut tokens: Vec<_> = deliveries
            .iter()
            .map(|(t, _)| t.push_token.as_str())
            .collect();
        tokens.sort_unstable();
        assert_eq!(tokens, ["tok_a", "tok_b"]);
        for (_, payload) in &deliveries {
            let value = serde_json::to_value(payload).unwrap();
            let mut keys: Vec<_> = value
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(keys, ["environment_id", "opaque_nonce", "wake_kind"]);
            assert_eq!(
                value,
                json!({"environment_id": ENV, "wake_kind": "needs_you", "opaque_nonce": NONCE})
            );
        }
        assert_eq!(h.state.metrics.wakeups(WakeKind::NeedsYou), 1);
        assert_eq!(h.state.metrics.wakeups_total(), 1);
    }

    #[actix_web::test]
    async fn extra_fields_are_rejected_before_anything_else() {
        let (h, key) = registered(Config::default(), PrivacyMode::Typed, &["tok"]);
        let app = test::init_service(build_app(h.state.clone())).await;
        for field in ["title", "prompt", "repo", "body"] {
            let mut body = wakeup_body(WakeKind::NeedsYou, NONCE);
            body[field] = json!("leak");
            let sig = sign(
                &key,
                &crypto::wakeup_message(ENV, WakeKind::NeedsYou, NONCE),
            );
            let req = TestRequest::post()
                .uri("/v1/wakeups")
                .insert_header((HEADER_SIG, sig))
                .set_json(body);
            let (status, body) = send!(app, req);
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
            assert_eq!(body["error"], "unknown_field", "{field}");
        }
        assert!(h.sink.deliveries().is_empty());
    }

    #[actix_web::test]
    async fn generic_coercion_from_request_env_and_server_policy() {
        // request asks generic
        let (h, key) = registered(Config::default(), PrivacyMode::Typed, &["tok"]);
        let app = test::init_service(build_app(h.state.clone())).await;
        let (status, _) = send!(app, post_wakeup(&key, WakeKind::Generic, NONCE));
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(h.sink.deliveries()[0].1.wake_kind, WakeKind::Generic);

        // environment registered generic
        let (h, key) = registered(Config::default(), PrivacyMode::Generic, &["tok"]);
        let app = test::init_service(build_app(h.state.clone())).await;
        send!(app, post_wakeup(&key, WakeKind::CiFailed, NONCE));
        assert_eq!(h.sink.deliveries()[0].1.wake_kind, WakeKind::Generic);
        assert_eq!(h.state.metrics.wakeups(WakeKind::Generic), 1);
        assert_eq!(h.state.metrics.wakeups(WakeKind::CiFailed), 0);

        // server policy generic, applied live
        let (h, key) = registered(Config::default(), PrivacyMode::Typed, &["tok"]);
        let app = test::init_service(build_app(h.state.clone())).await;
        send!(app, post_wakeup(&key, WakeKind::WaveDone, NONCE));
        h.state.set_wake_policy(PrivacyMode::Generic);
        send!(
            app,
            post_wakeup(&key, WakeKind::WaveDone, "nonce_nonce_other")
        );
        let kinds: Vec<_> = h
            .sink
            .deliveries()
            .iter()
            .map(|(_, p)| p.wake_kind)
            .collect();
        assert_eq!(kinds, [WakeKind::WaveDone, WakeKind::Generic]);
    }

    #[actix_web::test]
    async fn replay_is_409_until_the_nonce_expires() {
        let (h, key) = registered(Config::default(), PrivacyMode::Typed, &["tok"]);
        let app = test::init_service(build_app(h.state.clone())).await;
        let (status, _) = send!(app, post_wakeup(&key, WakeKind::NeedsYou, NONCE));
        assert_eq!(status, StatusCode::ACCEPTED);

        let (status, body) = send!(app, post_wakeup(&key, WakeKind::NeedsYou, NONCE));
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::CONFLICT, Some("replay"))
        );
        assert_eq!(h.sink.deliveries().len(), 1);
        assert_eq!(h.state.metrics.wakeups_total(), 1);

        h.clock.advance(NONCE_TTL_MS);
        let (status, _) = send!(app, post_wakeup(&key, WakeKind::NeedsYou, NONCE));
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    #[actix_web::test]
    async fn bad_signatures_are_400_and_never_burn_the_nonce() {
        let (h, key) = registered(Config::default(), PrivacyMode::Typed, &["tok"]);
        let app = test::init_service(build_app(h.state.clone())).await;

        let forged = post_wakeup(&signing_key(2), WakeKind::NeedsYou, NONCE);
        let (status, body) = send!(app, forged);
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("bad_signature"))
        );

        let sig_for_other_kind = sign(&key, &crypto::wakeup_message(ENV, WakeKind::Generic, NONCE));
        let mismatched = TestRequest::post()
            .uri("/v1/wakeups")
            .insert_header((HEADER_SIG, sig_for_other_kind))
            .set_json(wakeup_body(WakeKind::NeedsYou, NONCE));
        let (_, body) = send!(app, mismatched);
        assert_eq!(body["error"], "bad_signature");

        let unsigned = TestRequest::post()
            .uri("/v1/wakeups")
            .set_json(wakeup_body(WakeKind::NeedsYou, NONCE));
        let (status, body) = send!(app, unsigned);
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("missing_signature"))
        );

        let garbage = TestRequest::post()
            .uri("/v1/wakeups")
            .insert_header((HEADER_SIG, "***"))
            .set_json(wakeup_body(WakeKind::NeedsYou, NONCE));
        let (status, _) = send!(app, garbage);
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(h.sink.deliveries().is_empty());

        let (status, _) = send!(app, post_wakeup(&key, WakeKind::NeedsYou, NONCE));
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "legitimate sender can still use the nonce"
        );
    }

    #[actix_web::test]
    async fn unknown_env_is_404_and_invalid_nonce_is_400() {
        let (h, key) = registered(Config::default(), PrivacyMode::Typed, &["tok"]);
        let app = test::init_service(build_app(h.state.clone())).await;

        let mut body = wakeup_body(WakeKind::NeedsYou, NONCE);
        body["environment_id"] = json!("nope");
        let req = TestRequest::post()
            .uri("/v1/wakeups")
            .insert_header((HEADER_SIG, "AA"))
            .set_json(body);
        let (status, body) = send!(app, req);
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::NOT_FOUND, Some("not_found"))
        );

        let (status, body) = send!(app, post_wakeup(&key, WakeKind::NeedsYou, "short"));
        assert_eq!(
            (status, body["error"].as_str()),
            (StatusCode::BAD_REQUEST, Some("invalid_nonce"))
        );
    }

    #[actix_web::test]
    async fn unregistered_env_stops_receiving_wakeups() {
        let (h, key) = registered(Config::default(), PrivacyMode::Typed, &["tok"]);
        let app = test::init_service(build_app(h.state.clone())).await;
        let delete = TestRequest::delete()
            .uri("/v1/push/registrations")
            .set_json(unregistration_json(
                &key,
                ENV,
                "tok",
                PrivacyMode::Typed,
                TEST_START_MS + 1,
            ));
        let (status, _) = send!(app, delete);
        assert_eq!(status, StatusCode::OK);

        let (status, _) = send!(app, post_wakeup(&key, WakeKind::NeedsYou, NONCE));
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(h.sink.deliveries().is_empty());
    }

    #[test]
    fn nonces_are_single_use_per_environment_until_ttl() {
        let nonces = WakeupNonces::new();
        assert_eq!(nonces.check_and_insert("a", "n1", 0), NonceCheck::Fresh);
        assert_eq!(nonces.check_and_insert("a", "n1", 1), NonceCheck::Replay);
        assert_eq!(nonces.check_and_insert("b", "n1", 1), NonceCheck::Fresh);
        assert_eq!(
            nonces.check_and_insert("a", "n1", NONCE_TTL_MS - 1),
            NonceCheck::Replay
        );
        assert_eq!(
            nonces.check_and_insert("a", "n1", NONCE_TTL_MS),
            NonceCheck::Fresh
        );
    }

    #[test]
    fn nonce_cache_is_bounded_without_evicting_live_nonces() {
        let nonces = WakeupNonces::new();
        for i in 0..MAX_NONCES_PER_ENV {
            assert_eq!(
                nonces.check_and_insert("a", &format!("n{i}"), 0),
                NonceCheck::Fresh
            );
        }
        assert_eq!(nonces.check_and_insert("a", "extra", 1), NonceCheck::Full);
        assert_eq!(nonces.check_and_insert("a", "n0", 1), NonceCheck::Replay);
        assert_eq!(nonces.check_and_insert("b", "extra", 1), NonceCheck::Fresh);
        assert_eq!(
            nonces.check_and_insert("a", "extra", NONCE_TTL_MS + 1),
            NonceCheck::Fresh,
            "expired nonces are swept to make room"
        );
        let inner = nonces.inner.lock().unwrap();
        assert!(
            !inner.by_env.contains_key("b"),
            "empty environments are dropped on sweep"
        );
        assert_eq!(inner.total, 1);
    }

    #[test]
    fn nonce_cache_has_a_global_bound() {
        let nonces = WakeupNonces::new();
        let envs = MAX_NONCES_TOTAL / MAX_NONCES_PER_ENV;
        for env in 0..envs {
            for i in 0..MAX_NONCES_PER_ENV {
                assert_eq!(
                    nonces.check_and_insert(&format!("e{env}"), &format!("n{i}"), 0),
                    NonceCheck::Fresh
                );
            }
        }
        let filled = envs * MAX_NONCES_PER_ENV;
        for i in 0..(MAX_NONCES_TOTAL - filled) {
            assert_eq!(
                nonces.check_and_insert("rest", &format!("n{i}"), 0),
                NonceCheck::Fresh
            );
        }
        assert_eq!(nonces.check_and_insert("late", "n", 1), NonceCheck::Full);
    }

    /// Reports every token starting with `dead` as permanently invalid.
    struct DeadTokenSink;

    #[async_trait::async_trait]
    impl crate::push::PushSink for DeadTokenSink {
        async fn deliver(
            &self,
            target: &crate::push::PushTarget,
            _payload: &WakeupPayload,
        ) -> Result<(), PushError> {
            if target.push_token.starts_with("dead") {
                Err(PushError::InvalidToken)
            } else {
                Ok(())
            }
        }

        fn ready(&self) -> bool {
            true
        }
    }

    #[actix_web::test]
    async fn invalid_tokens_are_pruned_and_the_rest_still_deliver() {
        let clock = std::sync::Arc::new(crate::clock::ManualClock::new(TEST_START_MS));
        let state = actix_web::web::Data::new(AppState::new(
            Config::default(),
            clock,
            std::sync::Arc::new(DeadTokenSink),
        ));
        let key = signing_key(1);
        for token in ["dead_1", "live_1"] {
            let body = registration_json(&key, ENV, token, PrivacyMode::Typed, TEST_START_MS);
            let req = serde_json::from_value(body).unwrap();
            state.push.register(&req, TEST_START_MS).unwrap();
        }
        let app = test::init_service(build_app(state.clone())).await;

        let (status, body) = send!(app, post_wakeup(&key, WakeKind::NeedsYou, NONCE));
        assert_eq!(
            (status, body),
            (StatusCode::ACCEPTED, json!({"delivered": 1}))
        );
        let route = state.push.wake_route(ENV).unwrap();
        let tokens: Vec<_> = route
            .targets
            .iter()
            .map(|t| t.push_token.as_str())
            .collect();
        assert_eq!(tokens, ["live_1"]);

        let (status, body) = send!(
            app,
            post_wakeup(&key, WakeKind::NeedsYou, "nonce_nonce_other")
        );
        assert_eq!(
            (status, body),
            (StatusCode::ACCEPTED, json!({"delivered": 1}))
        );
    }
}
