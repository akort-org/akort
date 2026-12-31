// SPDX-License-Identifier: AGPL-3.0-only
//! HTTP(S) transfer, redirect, cancellation, and range-validation helpers for update staging.

use std::time::Duration;

use bytes::Bytes;
use http::{HeaderValue, Method, Request, StatusCode, Uri, header};
use http_body_util::{BodyExt, Empty};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use tokio::sync::watch;

use super::{HttpClient, MAX_REDIRECTS, UPDATER_USER_AGENT};
use crate::error::DaemonError;
use crate::updater::manifest::validate_update_url;

/// Builds an HTTP(S) client enforcing HTTPS-only unless `allow_http_loopback` is explicitly set for tests.
pub(super) fn build_http_client(
    allow_http_loopback: bool,
    extra_root_certs_der: &[Vec<u8>],
) -> HttpClient {
    let (tls, _) = akort_daemon_kernel::net::tls_client_config(extra_root_certs_der);
    let builder = HttpsConnectorBuilder::new().with_tls_config(tls);
    let connector = if allow_http_loopback {
        builder.https_or_http().enable_http1().build()
    } else {
        builder.https_only().enable_http1().build()
    };
    Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .build(connector)
}

/// Fetches a small response body (such as `release-manifest.json`) with redirect validation,
/// timeout, and a hard byte cap.
#[doc(hidden)]
pub async fn fetch_bytes_capped(
    url: &str,
    max_bytes: usize,
    allow_http_loopback: bool,
    extra_root_certs_der: &[Vec<u8>],
    timeout: Duration,
) -> Result<Vec<u8>, DaemonError> {
    let client = build_http_client(allow_http_loopback, extra_root_certs_der);
    let response =
        send_with_redirects(&client, url, None, allow_http_loopback, timeout, None).await?;

    if response.status() != StatusCode::OK {
        return Err(DaemonError::QuarantineRejected(format!(
            "manifest fetch failed with HTTP {}",
            response.status().as_u16()
        )));
    }
    if let Some(len) = parse_content_length(response.headers())?
        && len > max_bytes as u64
    {
        return Err(DaemonError::QuarantineRejected(format!(
            "manifest response Content-Length {len} exceeds cap {max_bytes}"
        )));
    }

    let mut body = response.into_body();
    let mut out = Vec::new();
    while let Some(frame) = tokio::time::timeout(timeout, body.frame())
        .await
        .map_err(|_| DaemonError::QuarantineRejected("manifest body read timed out".into()))?
    {
        let frame = frame.map_err(|err| {
            DaemonError::QuarantineRejected(format!("manifest body read failed: {err}"))
        })?;
        if let Some(chunk) = frame.data_ref() {
            if out.len().saturating_add(chunk.len()) > max_bytes {
                return Err(DaemonError::QuarantineRejected(format!(
                    "manifest body exceeded cap of {max_bytes} bytes"
                )));
            }
            out.extend_from_slice(chunk);
        }
    }
    Ok(out)
}

pub(super) async fn send_with_redirects(
    client: &HttpClient,
    initial_url: &str,
    range_start: Option<u64>,
    allow_http_loopback: bool,
    timeout: Duration,
    mut cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<http::Response<hyper::body::Incoming>, DaemonError> {
    let mut current_uri = validate_update_url(initial_url, allow_http_loopback)?;
    for redirects in 0..=MAX_REDIRECTS {
        check_cancelled(cancel.as_deref())?;
        let mut builder = Request::builder()
            .method(Method::GET)
            .uri(current_uri.clone())
            .header(header::USER_AGENT, UPDATER_USER_AGENT);
        if let Some(start) = range_start {
            let range_val = HeaderValue::try_from(format!("bytes={start}-"))
                .map_err(|_| DaemonError::Invalid("invalid Range header".into()))?;
            builder = builder.header(header::RANGE, range_val);
        }
        let req = builder
            .body(Empty::new())
            .map_err(|err| DaemonError::Invalid(format!("failed to build HTTP request: {err}")))?;

        let resp = send_request_with_cancel(client, req, timeout, cancel.as_deref_mut()).await?;
        let status = resp.status();
        if matches!(
            status,
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            if redirects == MAX_REDIRECTS {
                return Err(DaemonError::QuarantineRejected(format!(
                    "update download exceeded maximum redirects ({MAX_REDIRECTS})"
                )));
            }
            let location = resp
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    DaemonError::QuarantineRejected(
                        "redirect response missing Location header".into(),
                    )
                })?;
            let resolved = resolve_redirect(&current_uri, location)?;
            current_uri = validate_update_url(&resolved, allow_http_loopback)?;
            continue;
        }
        return Ok(resp);
    }
    Err(DaemonError::QuarantineRejected(
        "update download exceeded maximum redirects".into(),
    ))
}

async fn send_request_with_cancel(
    client: &HttpClient,
    req: Request<Empty<Bytes>>,
    timeout: Duration,
    cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<http::Response<hyper::body::Incoming>, DaemonError> {
    let fut = tokio::time::timeout(timeout, client.request(req));
    match cancel {
        Some(rx) => {
            if *rx.borrow() {
                return Err(DaemonError::Invalid("update staging cancelled".into()));
            }
            tokio::select! {
                res = fut => res
                    .map_err(|_| DaemonError::QuarantineRejected("update request timed out".into()))?
                    .map_err(|err| DaemonError::QuarantineRejected(format!("update request failed: {err}"))),
                _ = wait_for_cancel(rx) => Err(DaemonError::Invalid("update staging cancelled".into())),
            }
        }
        None => fut
            .await
            .map_err(|_| DaemonError::QuarantineRejected("update request timed out".into()))?
            .map_err(|err| {
                DaemonError::QuarantineRejected(format!("update request failed: {err}"))
            }),
    }
}

pub(super) async fn next_frame_with_cancel(
    body: &mut hyper::body::Incoming,
    timeout: Duration,
    cancel: Option<&mut watch::Receiver<bool>>,
) -> Result<Option<hyper::body::Frame<Bytes>>, DaemonError> {
    let fut = tokio::time::timeout(timeout, body.frame());
    let next = match cancel {
        Some(rx) => {
            if *rx.borrow() {
                return Err(DaemonError::Invalid("update staging cancelled".into()));
            }
            tokio::select! {
                res = fut => res
                    .map_err(|_| DaemonError::QuarantineRejected("update download stalled".into()))?,
                _ = wait_for_cancel(rx) => return Err(DaemonError::Invalid("update staging cancelled".into())),
            }
        }
        None => fut
            .await
            .map_err(|_| DaemonError::QuarantineRejected("update download stalled".into()))?,
    };
    match next {
        Some(Ok(frame)) => Ok(Some(frame)),
        Some(Err(err)) => Err(DaemonError::QuarantineRejected(format!(
            "update download stream interrupted: {err}"
        ))),
        None => Ok(None),
    }
}

async fn wait_for_cancel(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            // Sender dropped without cancelling; park forever so select waits on IO.
            std::future::pending::<()>().await;
        }
    }
}

pub(super) fn check_cancelled(cancel: Option<&watch::Receiver<bool>>) -> Result<(), DaemonError> {
    if cancel.is_some_and(|rx| *rx.borrow()) {
        return Err(DaemonError::Invalid("update staging cancelled".into()));
    }
    Ok(())
}

pub(super) fn resolve_redirect(base: &Uri, location: &str) -> Result<String, DaemonError> {
    if location.is_empty() {
        return Err(DaemonError::QuarantineRejected(
            "empty redirect Location header".into(),
        ));
    }
    if location.starts_with("https://") || location.starts_with("http://") {
        return Ok(location.to_owned());
    }
    let scheme = base
        .scheme_str()
        .ok_or_else(|| DaemonError::Invalid("redirect base missing scheme".into()))?;
    let authority = base
        .authority()
        .ok_or_else(|| DaemonError::Invalid("redirect base missing authority".into()))?;
    if let Some(rest) = location.strip_prefix("//") {
        return Ok(format!("{scheme}://{rest}"));
    }
    if location.starts_with('?') {
        return Ok(format!("{scheme}://{authority}{}{location}", base.path()));
    }
    if location.starts_with('/') {
        return Ok(format!("{scheme}://{authority}{location}"));
    }
    // Resolve relative path against base directory per RFC 3986 §5.2.3 & §5.2.4.
    let (rel_path, rel_query) = match location.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (location, None),
    };
    let merged = if base.path().is_empty() {
        format!("/{rel_path}")
    } else if let Some(idx) = base.path().rfind('/') {
        format!("{}{rel_path}", &base.path()[..=idx])
    } else {
        format!("/{rel_path}")
    };
    let normalized = remove_dot_segments(&merged);
    let mut resolved = format!("{scheme}://{authority}{normalized}");
    if let Some(query) = rel_query {
        resolved.push('?');
        resolved.push_str(query);
    }
    Ok(resolved)
}

/// RFC 3986 §5.2.4 dot-segment removal preserving non-dot empty segments and trailing slashes.
fn remove_dot_segments(input: &str) -> String {
    let mut buf = input;
    let mut out: Vec<&str> = Vec::new();
    let mut leading_slash = false;
    let mut trailing_slash = false;

    if let Some(rest) = buf.strip_prefix('/') {
        leading_slash = true;
        buf = rest;
    }
    for seg in buf.split('/') {
        match seg {
            "." => {
                trailing_slash = true;
            }
            ".." => {
                out.pop();
                trailing_slash = true;
            }
            other => {
                out.push(other);
                trailing_slash = false;
            }
        }
    }
    let mut result = String::new();
    if leading_slash {
        result.push('/');
    }
    result.push_str(&out.join("/"));
    if trailing_slash && !result.ends_with('/') {
        result.push('/');
    }
    result
}

pub(super) fn parse_content_length(headers: &http::HeaderMap) -> Result<Option<u64>, DaemonError> {
    let Some(val) = headers.get(header::CONTENT_LENGTH) else {
        return Ok(None);
    };
    let text = val
        .to_str()
        .map_err(|_| DaemonError::QuarantineRejected("non-ASCII Content-Length header".into()))?;
    let parsed = text.trim().parse::<u64>().map_err(|_| {
        DaemonError::QuarantineRejected(format!("invalid Content-Length header: {text:?}"))
    })?;
    Ok(Some(parsed))
}

pub(super) fn validate_full_content_length(
    headers: &http::HeaderMap,
    expected_size: u64,
    effective_max: u64,
) -> Result<(), DaemonError> {
    if let Some(len) = parse_content_length(headers)? {
        if len > effective_max || len > expected_size {
            return Err(DaemonError::QuarantineRejected(format!(
                "update download Content-Length {len} exceeds expected {expected_size} / cap {effective_max}"
            )));
        }
        if len < expected_size {
            return Err(DaemonError::QuarantineRejected(format!(
                "truncated update download: Content-Length {len} is less than expected {expected_size}"
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_content_range(
    headers: &http::HeaderMap,
    expected_start: u64,
    expected_total: u64,
) -> Result<u64, DaemonError> {
    let raw = headers
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            DaemonError::QuarantineRejected(
                "206 Partial Content response missing Content-Range header".into(),
            )
        })?;
    let rest = raw.trim().strip_prefix("bytes ").ok_or_else(|| {
        DaemonError::QuarantineRejected(format!("invalid Content-Range unit: {raw:?}"))
    })?;
    let (range_part, total_part) = rest.split_once('/').ok_or_else(|| {
        DaemonError::QuarantineRejected(format!("invalid Content-Range syntax: {raw:?}"))
    })?;
    let (start_s, end_s) = range_part.split_once('-').ok_or_else(|| {
        DaemonError::QuarantineRejected(format!("invalid Content-Range bounds: {raw:?}"))
    })?;
    let start: u64 = start_s.parse().map_err(|_| {
        DaemonError::QuarantineRejected(format!("invalid Content-Range start: {raw:?}"))
    })?;
    let end: u64 = end_s.parse().map_err(|_| {
        DaemonError::QuarantineRejected(format!("invalid Content-Range end: {raw:?}"))
    })?;
    let total: u64 = total_part.parse().map_err(|_| {
        DaemonError::QuarantineRejected(format!("invalid Content-Range total: {raw:?}"))
    })?;
    let max_end = expected_total
        .checked_sub(1)
        .ok_or_else(|| DaemonError::QuarantineRejected("empty expected artifact size".into()))?;
    if start != expected_start || end < start || end > max_end || total != expected_total {
        return Err(DaemonError::QuarantineRejected(format!(
            "Content-Range {raw:?} does not match expected start {expected_start}..={max_end}/{expected_total}"
        )));
    }
    Ok(end)
}
