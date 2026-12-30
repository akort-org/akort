//! Akort zero-knowledge coordination server: rendezvous, tunnel relay, push wakeups, revocations.
#![forbid(unsafe_code)]

pub mod admin;
pub mod clock;
pub mod config;
pub mod crypto;
pub mod error;
pub mod metrics;
pub mod ops;
pub mod push;
pub mod ratelimit;
pub mod rendezvous;
pub mod revocation;
pub mod state;
pub mod tunnel;
pub mod wakeup;
pub mod wire;

use actix_cors::Cors;
use actix_web::body::MessageBody;
use actix_web::dev::{ServiceFactory, ServiceRequest, ServiceResponse};
use actix_web::error::{JsonPayloadError, PathError, QueryPayloadError};
use actix_web::http::header;
use actix_web::middleware::DefaultHeaders;
use actix_web::{App, web};
use futures_util::StreamExt;

use crate::config::Config;
use crate::error::ApiError;
use crate::state::AppState;

fn json_error(err: JsonPayloadError) -> ApiError {
    match err {
        JsonPayloadError::Deserialize(e) => ApiError::from_deserialize(&e, "invalid_body"),
        JsonPayloadError::Overflow { .. } | JsonPayloadError::OverflowKnownLength { .. } => {
            ApiError::PayloadTooLarge
        }
        JsonPayloadError::ContentType => ApiError::Validation("invalid_content_type"),
        _ => ApiError::Validation("invalid_body"),
    }
}

fn query_error(err: QueryPayloadError) -> ApiError {
    match err {
        QueryPayloadError::Deserialize(e) => ApiError::from_deserialize(&e, "invalid_query"),
        _ => ApiError::Validation("invalid_query"),
    }
}

fn path_error(_: PathError) -> ApiError {
    ApiError::Validation("invalid_path")
}

/// Reads a request body up to `limit` bytes; call it only after the route's gate has passed.
pub async fn read_body(mut payload: web::Payload, limit: usize) -> Result<web::Bytes, ApiError> {
    let mut body = web::BytesMut::new();
    while let Some(chunk) = payload.next().await {
        let chunk = chunk.map_err(|_| ApiError::Validation("invalid_body"))?;
        if body.len() + chunk.len() > limit {
            return Err(ApiError::PayloadTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

fn portal_cors(origins: &[String], methods: &[&str], headers: &[header::HeaderName]) -> Cors {
    origins
        .iter()
        .fold(Cors::default(), |cors, origin| cors.allowed_origin(origin))
        .allowed_methods(methods.iter().copied())
        .allowed_headers(headers.to_vec())
        .max_age(600)
}

/// Registers every contract route. CORS (from `COORD_PORTAL_ORIGINS`) covers `/v1/admin`,
/// `/v1/revocations` and `/v2/ns/{ns}/revocations`, but never `/v2/ns/{ns}/signers`, which only
/// daemons call; rendezvous responses are `Cache-Control: no-store`.
pub fn configure(cfg: &mut web::ServiceConfig, config: &Config) {
    let origins = &config.portal_origins;
    cfg.app_data(
        web::JsonConfig::default()
            .limit(wire::MAX_JSON_BODY_BYTES)
            .error_handler(|err, _| json_error(err).into()),
    )
    .app_data(web::PayloadConfig::new(wire::MAX_JSON_BODY_BYTES))
    .app_data(web::QueryConfig::default().error_handler(|err, _| query_error(err).into()))
    .app_data(web::PathConfig::default().error_handler(|err, _| path_error(err).into()))
    .route("/healthz", web::get().to(ops::healthz))
    .route("/readyz", web::get().to(ops::readyz))
    .route("/metrics", web::get().to(ops::metrics))
    .service(
        web::scope("/v1/rendezvous")
            .wrap(DefaultHeaders::new().add((header::CACHE_CONTROL, "no-store")))
            .route("", web::post().to(rendezvous::create))
            .route("/{handle}", web::get().to(rendezvous::take)),
    )
    .route("/v1/tunnel", web::get().to(tunnel::ws))
    .route("/v1/relay", web::post().to(tunnel::relay_post))
    .route("/v1/push/registrations", web::put().to(push::register))
    .route("/v1/push/registrations", web::delete().to(push::unregister))
    .route("/v1/wakeups", web::post().to(wakeup::post))
    .service(
        web::scope("/v1/revocations")
            .wrap(portal_cors(
                origins,
                &["GET", "POST"],
                &[header::CONTENT_TYPE],
            ))
            .route("", web::post().to(revocation::post))
            .route("/{environment_id}", web::get().to(revocation::list)),
    )
    .service(
        web::scope("/v2/ns/{ns}")
            .route("/signers", web::post().to(revocation::enroll_v2))
            .service(
                web::resource("/revocations")
                    .wrap(
                        portal_cors(origins, &["POST"], &[header::CONTENT_TYPE])
                            .expose_headers([header::RETRY_AFTER]),
                    )
                    .route(web::post().to(revocation::post_v2))
                    .route(web::get().to(revocation::list_v2)),
            ),
    )
    .service(
        web::scope("/v1/admin")
            .wrap(portal_cors(
                origins,
                &["GET", "PUT"],
                &[header::AUTHORIZATION, header::CONTENT_TYPE],
            ))
            .route("/overview", web::get().to(admin::overview))
            .route("/environments", web::get().to(admin::environments))
            .route("/wake-policy", web::put().to(admin::set_wake_policy)),
    );
}

/// The one app factory used by `main` and by tests.
pub fn build_app(
    state: web::Data<AppState>,
) -> App<
    impl ServiceFactory<
        ServiceRequest,
        Config = (),
        Response = ServiceResponse<impl MessageBody>,
        Error = actix_web::Error,
        InitError = (),
    >,
> {
    let config = state.config.clone();
    App::new()
        .app_data(state)
        .configure(|cfg| configure(cfg, &config))
}

/// Deterministic wiring for unit and integration tests: manual clock + memory push sink.
pub mod testing {
    use std::sync::Arc;

    use actix_web::web;

    use crate::clock::ManualClock;
    use crate::config::Config;
    use crate::push::MemorySink;
    use crate::state::AppState;

    pub const TEST_START_MS: u64 = 1_700_000_000_000;

    pub struct TestHarness {
        pub state: web::Data<AppState>,
        pub clock: Arc<ManualClock>,
        pub sink: Arc<MemorySink>,
    }

    pub fn harness(config: Config) -> TestHarness {
        let clock = Arc::new(ManualClock::new(TEST_START_MS));
        let sink = Arc::new(MemorySink::new());
        let state = web::Data::new(AppState::new(config, clock.clone(), sink.clone()));
        TestHarness { state, clock, sink }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::http::StatusCode;
    use actix_web::test;

    #[actix_web::test]
    async fn every_contract_route_is_registered() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let routes = [
            ("GET", "/healthz"),
            ("GET", "/readyz"),
            ("GET", "/metrics"),
            ("POST", "/v1/rendezvous"),
            ("GET", "/v1/rendezvous/hhhhhhhhhhhhhhhhhhhhhh"),
            ("GET", "/v1/tunnel"),
            ("POST", "/v1/relay"),
            ("PUT", "/v1/push/registrations"),
            ("DELETE", "/v1/push/registrations"),
            ("POST", "/v1/wakeups"),
            ("POST", "/v1/revocations"),
            ("GET", "/v1/revocations/env"),
            ("POST", "/v2/ns/ns/signers"),
            ("POST", "/v2/ns/ns/revocations"),
            ("GET", "/v2/ns/ns/revocations"),
            ("GET", "/v1/admin/overview"),
            ("GET", "/v1/admin/environments"),
            ("PUT", "/v1/admin/wake-policy"),
        ];
        for (method, path) in routes {
            let req = test::TestRequest::default()
                .method(method.parse().unwrap())
                .uri(path)
                .to_request();
            let resp = test::call_service(&app, req).await;
            assert!(
                resp.request().match_pattern().is_some(),
                "{method} {path} not routed"
            );
            assert_ne!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        }
    }

    #[actix_web::test]
    async fn json_unknown_field_maps_to_contract_error() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let req = test::TestRequest::post()
            .uri("/v1/wakeups")
            .set_json(serde_json::json!({
                "environment_id": "env",
                "wake_kind": "needs_you",
                "opaque_nonce": "nnnnnnnnnnnnnnnn",
                "prompt": "leak"
            }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body: wire::ErrorBody = test::read_body_json(resp).await;
        assert_eq!(body.error, "unknown_field");
    }

    #[actix_web::test]
    async fn oversized_and_malformed_bodies_use_the_wire_error_shape() {
        let h = testing::harness(Config::default());
        let app = test::init_service(build_app(h.state.clone())).await;
        let big = vec![b'x'; wire::MAX_JSON_BODY_BYTES + 1];
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/v1/wakeups")
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .set_payload(big)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body: wire::ErrorBody = test::read_body_json(resp).await;
        assert_eq!(body.error, "payload_too_large");
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/v1/wakeups")
                .set_payload("{}")
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body: wire::ErrorBody = test::read_body_json(resp).await;
        assert_eq!(body.error, "invalid_content_type");
    }

    #[actix_web::test]
    async fn read_body_enforces_the_cap_with_the_wire_error() {
        async fn echo(payload: web::Payload) -> Result<web::Bytes, ApiError> {
            read_body(payload, 4).await
        }
        let app = test::init_service(App::new().route("/", web::post().to(echo))).await;
        let ok = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/")
                .set_payload("abcd")
                .to_request(),
        )
        .await;
        assert_eq!(ok.status(), StatusCode::OK);
        let over = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/")
                .set_payload("abcde")
                .to_request(),
        )
        .await;
        assert_eq!(over.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let body: wire::ErrorBody = test::read_body_json(over).await;
        assert_eq!(body.error, "payload_too_large");
    }

    #[actix_web::test]
    async fn revocation_cors_follows_the_portal_allowlist() {
        let config = Config {
            portal_origins: vec!["https://portal.example".into()],
            ..Config::default()
        };
        let h = testing::harness(config);
        let app = test::init_service(build_app(h.state.clone())).await;
        let ns = crypto::namespace_of(&[1; 32]);
        let revocations = format!("/v2/ns/{ns}/revocations");
        let signers = format!("/v2/ns/{ns}/signers");
        let preflight = |origin: &'static str, method: &'static str, path: &str| {
            test::TestRequest::default()
                .method(actix_web::http::Method::OPTIONS)
                .uri(path)
                .insert_header((header::ORIGIN, origin))
                .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, method))
                .insert_header((header::ACCESS_CONTROL_REQUEST_HEADERS, "content-type"))
                .to_request()
        };
        let ok = test::call_service(
            &app,
            preflight("https://portal.example", "POST", &revocations),
        )
        .await;
        assert_eq!(ok.status(), StatusCode::OK);
        for (name, value) in [
            (
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                "https://portal.example",
            ),
            (header::ACCESS_CONTROL_ALLOW_METHODS, "POST"),
            (header::ACCESS_CONTROL_ALLOW_HEADERS, "content-type"),
        ] {
            assert_eq!(ok.headers().get(&name).unwrap(), value, "{name}");
        }
        for (origin, method, path) in [
            ("https://evil.example", "POST", &revocations),
            ("https://portal.example", "GET", &revocations),
            ("https://portal.example", "POST", &signers),
        ] {
            let denied = test::call_service(&app, preflight(origin, method, path)).await;
            assert!(!denied.status().is_success(), "{origin} {method} {path}");
            assert!(
                denied
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .is_none(),
                "{origin} {method} {path}"
            );
        }

        let post = |origin: &'static str, path: &str| {
            test::TestRequest::post()
                .uri(path)
                .insert_header((header::ORIGIN, origin))
                .set_payload("{}")
                .to_request()
        };
        let readable = test::call_service(&app, post("https://portal.example", &revocations)).await;
        assert_eq!(readable.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            readable
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "https://portal.example"
        );
        assert_eq!(
            readable
                .headers()
                .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
                .unwrap(),
            "retry-after"
        );
        for (origin, path) in [
            ("https://evil.example", &revocations),
            ("https://portal.example", &signers),
        ] {
            let unreadable = test::call_service(&app, post(origin, path)).await;
            assert!(
                unreadable
                    .headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .is_none(),
                "{origin} {path}"
            );
        }
    }

    #[actix_web::test]
    async fn admin_preflight_allows_configured_origin_only() {
        let config = Config {
            portal_origins: vec!["https://portal.example".into()],
            ..Config::default()
        };
        let h = testing::harness(config);
        let app = test::init_service(build_app(h.state.clone())).await;
        let preflight = |origin: &'static str| {
            test::TestRequest::default()
                .method(actix_web::http::Method::OPTIONS)
                .uri("/v1/admin/overview")
                .insert_header((header::ORIGIN, origin))
                .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, "GET"))
                .to_request()
        };
        let ok = test::call_service(&app, preflight("https://portal.example")).await;
        assert_eq!(
            ok.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .unwrap(),
            "https://portal.example"
        );
        let denied = test::try_call_service(&app, preflight("https://evil.example")).await;
        let allow = denied.ok().and_then(|r| {
            r.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .cloned()
        });
        assert!(allow.is_none());
    }
}
