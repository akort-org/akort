use std::sync::OnceLock;
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, Uri};
use http_body_util::Empty;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};

use crate::pool::{ProbeOutcome, ProbeTarget};

/// Each reachability probe answers within this or counts as unreachable.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// An HTTP status that proves the provider path: any answer below 500 except 429, a 401 included.
pub fn proves_path(status: u16) -> bool {
    status < 500 && status != 429
}

/// `{base}/v1/models` under the Local /v1 route policy: no query, fragment or userinfo, cleartext only on loopback.
pub fn models_uri(base: &str) -> Option<Uri> {
    akort_accounts::endpoint_uri::local_v1_uri(base, "models").ok()
}

/// Longest model key a live listing may add to the catalogue.
pub const MAX_MODEL_KEY_BYTES: usize = 256;

/// Whether text a provider listed may name a model: not blank, bounded, no control characters.
pub fn usable_model_text(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= MAX_MODEL_KEY_BYTES
        && !text.chars().any(char::is_control)
}

type ProbeClient = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

fn probe_client() -> &'static ProbeClient {
    static CLIENT: OnceLock<ProbeClient> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let (tls, _) = akort_daemon_kernel::net::tls_client_config(&[]);
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .build();
        Client::builder(TokioExecutor::new())
            .pool_timer(TokioTimer::new())
            .build(connector)
    })
}

/// An adapter's fixed public base proves only an account without a configured endpoint; a configured one stays unproven here.
pub async fn probe_fixed_base(target: &ProbeTarget, base: &str) -> ProbeOutcome {
    match target.endpoint {
        Some(_) => ProbeOutcome::Unsupported,
        None => probe_base(base).await,
    }
}

/// One unauthenticated `GET {base}/v1/models` on public roots within [`PROBE_TIMEOUT`], for an adapter's fixed public base only.
pub async fn probe_base(base: &str) -> ProbeOutcome {
    let Some(uri) = models_uri(base) else {
        return ProbeOutcome::Unsupported;
    };
    let Ok(request) = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Empty::new())
    else {
        return ProbeOutcome::Unsupported;
    };
    match tokio::time::timeout(PROBE_TIMEOUT, probe_client().request(request)).await {
        Ok(Ok(response)) if proves_path(response.status().as_u16()) => ProbeOutcome::Reachable,
        _ => ProbeOutcome::Unreachable,
    }
}
