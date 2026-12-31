//! Asks a CLIProxy whether it accepts a client key: one `GET {base}/v1/models`, the only request this module makes.

use std::time::Duration;

use akort_accounts::endpoint_uri::route_uri;
use akort_daemon_kernel::net::tls_client_config;
use bytes::Bytes;
use http::header::{ACCEPT, AUTHORIZATION, HeaderValue, USER_AGENT};
use http::{Request, StatusCode};
use http_body_util::Empty;
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use zeroize::Zeroizing;

/// How long the proxy may take for the whole answer.
pub const CHECK_LIMIT: Duration = Duration::from_secs(10);
const CLIENT_USER_AGENT: &str = concat!("akort/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAnswer {
    /// 200: the proxy takes this key.
    Accepted,
    /// 401 or 403.
    Refused,
}

/// Follows no redirect, so the key never leaves the configured host. An error proves nothing and names no address or key.
pub async fn check_client_key(
    base_url: &str,
    key: &str,
    limit: Duration,
) -> Result<KeyAnswer, &'static str> {
    let uri = route_uri(base_url, "models").map_err(|_| "the CLIProxy base URL is not usable")?;
    let bearer = Zeroizing::new(format!("Bearer {key}"));
    let mut authorization =
        HeaderValue::from_str(&bearer).map_err(|_| "the client key is not a valid header value")?;
    authorization.set_sensitive(true);
    let request = Request::get(uri)
        .header(USER_AGENT, CLIENT_USER_AGENT)
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, authorization)
        .body(Empty::<Bytes>::new())
        .map_err(|_| "the client key check could not be built")?;
    let (tls, _) = tls_client_config(&[]);
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    let client = Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .pool_max_idle_per_host(0)
        .build(connector);
    let answered = tokio::time::timeout(limit, client.request(request))
        .await
        .map_err(|_| "the CLIProxy did not answer the client key check in time")?
        .map_err(|_| "the CLIProxy could not be reached for the client key check")?;
    match answered.status() {
        StatusCode::OK => Ok(KeyAnswer::Accepted),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Ok(KeyAnswer::Refused),
        status => {
            tracing::warn!(
                code = "client_key_check_unclear",
                status = status.as_u16(),
                "a CLIProxy answered the client key check with neither yes nor no"
            );
            Err("the CLIProxy gave no clear answer to the client key check")
        }
    }
}

#[cfg(test)]
mod tests;
