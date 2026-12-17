// SPDX-License-Identifier: AGPL-3.0-only
//! GitHub REST forge client over hyper-rustls with the public Web PKI roots.

use std::collections::BTreeMap;
use std::time::Duration as StdDuration;

use akort_proto::v1::CheckStatus;
use bytes::Bytes;
use http::{HeaderValue, Method, Request, Uri, header};
use http_body_util::{BodyExt, Empty, Limited};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use serde::Deserialize;

use super::{ForgeCheck, ForgeClient, ForgeError, ForgePr, ForgePrState, ForgeToken, GITHUB};
use crate::Io;
use crate::harness::adapters::local_v1::secret_ref;
use crate::state::SecretRef;

const API: &str = "https://api.github.com";
const REQUEST_TIMEOUT: StdDuration = StdDuration::from_secs(15);
const BODY_TIMEOUT: StdDuration = StdDuration::from_secs(15);
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const CHECK_PAGE_SIZE: usize = 100;
/// Check-run pages read per observation; more runs than this mark the checks incomplete.
pub const MAX_CHECK_PAGES: usize = 10;
/// A pending check standing in for runs past [`MAX_CHECK_PAGES`], so a partial read never gates green.
pub const INCOMPLETE_CHECK: &str = "akort/check-runs-incomplete";

type HttpsClient = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

/// `GET /repos/{owner}/{name}/pulls/{n}` and its head's check runs; `repo_id` must be `owner/name`.
pub struct GithubClient {
    http: HttpsClient,
}

impl std::fmt::Debug for GithubClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubClient").finish_non_exhaustive()
    }
}

impl Default for GithubClient {
    fn default() -> Self {
        Self::new()
    }
}

impl GithubClient {
    pub fn new() -> Self {
        let (tls, _) = crate::harness::adapters::local_v1::tls_client_config(&[]);
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_only()
            .enable_http1()
            .build();
        Self {
            http: Client::builder(TokioExecutor::new())
                .pool_timer(TokioTimer::new())
                .build(connector),
        }
    }

    async fn get(&self, token: &ForgeToken, path: &str) -> Result<Bytes, ForgeError> {
        let response =
            tokio::time::timeout(REQUEST_TIMEOUT, self.http.request(request(token, path)?))
                .await
                .map_err(|_| ForgeError::Transient("request timed out".into()))?
                .map_err(|_| ForgeError::Transient("connection failed".into()))?;
        let status = response.status().as_u16();
        if let Some(limited) = super::rate_limited(status, response.headers()) {
            return Err(limited);
        }
        match status {
            200..=299 => {}
            401 | 403 => return Err(ForgeError::Unauthorized),
            404 => return Err(ForgeError::NotFound),
            other => return Err(ForgeError::Transient(format!("HTTP {other}"))),
        }
        read_body(response.into_body(), BODY_TIMEOUT).await
    }
}

/// Reads at most [`MAX_BODY_BYTES`] within `deadline`, so a server that stalls after its headers cannot hold the poller.
pub async fn read_body<B>(body: B, deadline: StdDuration) -> Result<Bytes, ForgeError>
where
    B: hyper::body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    tokio::time::timeout(deadline, Limited::new(body, MAX_BODY_BYTES).collect())
        .await
        .map_err(|_| ForgeError::Transient("response body timed out".into()))?
        .map(|collected| collected.to_bytes())
        .map_err(|_| ForgeError::Transient("response body unreadable".into()))
}

fn request(token: &ForgeToken, path: &str) -> Result<Request<Empty<Bytes>>, ForgeError> {
    let uri: Uri = format!("{API}{path}")
        .parse()
        .map_err(|_| ForgeError::Transient("invalid forge URI".into()))?;
    let mut auth = HeaderValue::try_from(format!("Bearer {}", token.expose()))
        .map_err(|_| ForgeError::Unauthorized)?;
    auth.set_sensitive(true);
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(header::AUTHORIZATION, auth)
        .header(header::ACCEPT, "application/vnd.github+json")
        .header(header::USER_AGENT, "akort-pr-sync")
        .header("x-github-api-version", "2022-11-28")
        .body(Empty::new())
        .map_err(|_| ForgeError::Transient("invalid forge request".into()))
}

/// The authenticated PR request; its `Authorization` header is marked sensitive so `Debug` never prints it.
pub fn pull_request_request(
    token: &ForgeToken,
    repo: &str,
    number: u64,
) -> Result<Request<Empty<Bytes>>, ForgeError> {
    if !super::repo::valid_repo(repo) {
        return Err(ForgeError::NotFound);
    }
    request(token, &format!("/repos/{repo}/pulls/{number}"))
}

#[derive(Deserialize)]
struct PullJson {
    state: String,
    #[serde(default)]
    merged: bool,
    head: HeadJson,
}

#[derive(Deserialize)]
struct HeadJson {
    sha: String,
}

#[derive(Deserialize)]
struct CheckRunsJson {
    #[serde(default)]
    total_count: usize,
    check_runs: Vec<CheckRunJson>,
}

#[derive(Deserialize)]
struct CheckRunJson {
    id: u64,
    name: String,
    #[serde(default)]
    app: Option<AppJson>,
    #[serde(default)]
    check_suite: Option<SuiteJson>,
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct AppJson {
    slug: String,
}

#[derive(Deserialize)]
struct SuiteJson {
    id: u64,
}

fn json<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Result<T, ForgeError> {
    serde_json::from_slice(body)
        .map_err(|_| ForgeError::Transient("response body is not the expected JSON".into()))
}

/// Suited runs keep the newest per `app/name#suite`, so a rerun replaces its own run; suite-less runs sharing `app/name` take the worst status. `incomplete` adds a pending stand-in.
fn reduce_checks(runs: &[CheckRunJson], incomplete: bool) -> Vec<ForgeCheck> {
    let mut latest: BTreeMap<String, &CheckRunJson> = BTreeMap::new();
    let mut suiteless = Vec::new();
    for run in runs {
        let app = run.app.as_ref().map_or("unknown", |app| app.slug.as_str());
        let Some(suite) = &run.check_suite else {
            suiteless.push(ForgeCheck {
                name: format!("{app}/{}", run.name),
                status: check_status(run),
            });
            continue;
        };
        let slot = latest
            .entry(format!("{app}/{}#{}", run.name, suite.id))
            .or_insert(run);
        if run.id > slot.id {
            *slot = run;
        }
    }
    let incomplete = incomplete.then(|| ForgeCheck {
        name: INCOMPLETE_CHECK.to_owned(),
        status: CheckStatus::Pending,
    });
    let all: Vec<ForgeCheck> = latest
        .into_iter()
        .map(|(name, run)| ForgeCheck {
            name,
            status: check_status(run),
        })
        .chain(suiteless)
        .chain(incomplete)
        .collect();
    super::worst_per_name(&all)
        .into_iter()
        .map(|(name, status)| ForgeCheck {
            name: name.to_owned(),
            status,
        })
        .collect()
}

/// Every check-run page of `head` up to [`MAX_CHECK_PAGES`]; a read that ends short of or past `total_count` is incomplete.
async fn read_checks<F, Fut>(
    repo_id: &str,
    head: &str,
    fetch: &F,
) -> Result<Vec<ForgeCheck>, ForgeError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Bytes, ForgeError>>,
{
    let mut runs = Vec::new();
    for page in 1..=MAX_CHECK_PAGES {
        let path = format!(
            "/repos/{repo_id}/commits/{head}/check-runs?filter=all&per_page={CHECK_PAGE_SIZE}&page={page}"
        );
        let mut body: CheckRunsJson = json(&fetch(path).await?)?;
        let short = body.check_runs.len() < CHECK_PAGE_SIZE;
        runs.append(&mut body.check_runs);
        if short || runs.len() >= body.total_count {
            return Ok(reduce_checks(&runs, runs.len() != body.total_count));
        }
    }
    Ok(reduce_checks(&runs, true))
}

fn check_status(run: &CheckRunJson) -> CheckStatus {
    match (run.status.as_str(), run.conclusion.as_deref()) {
        ("completed", Some("success" | "neutral")) => CheckStatus::Success,
        ("completed", Some("skipped")) => CheckStatus::Skipped,
        ("completed", Some("cancelled" | "stale")) => CheckStatus::Cancelled,
        ("completed", _) => CheckStatus::Failure,
        ("in_progress", _) => CheckStatus::Running,
        _ => CheckStatus::Pending,
    }
}

fn hex_sha(sha: &str) -> bool {
    !sha.is_empty() && sha.len() <= 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// One PR observation over `fetch` (an API path to its body); a failed check-run read fails only `checks`.
pub async fn pull_request_with<F, Fut>(
    repo_id: &str,
    number: u64,
    fetch: F,
) -> Result<ForgePr, ForgeError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Bytes, ForgeError>>,
{
    if !super::repo::valid_repo(repo_id) {
        return Err(ForgeError::NotFound);
    }
    let pull: PullJson = json(&fetch(format!("/repos/{repo_id}/pulls/{number}")).await?)?;
    if !hex_sha(&pull.head.sha) {
        return Err(ForgeError::Transient("head sha is not hex".into()));
    }
    let state = match (pull.merged, pull.state.as_str()) {
        (true, _) => ForgePrState::Merged,
        (false, "closed") => ForgePrState::Closed,
        _ => ForgePrState::Open,
    };
    let checks = read_checks(repo_id, &pull.head.sha, &fetch).await;
    Ok(ForgePr {
        state,
        checks,
        head_sha: pull.head.sha,
    })
}

impl ForgeClient for GithubClient {
    fn pull_request<'a>(
        &'a self,
        token: &'a ForgeToken,
        repo_id: &'a str,
        number: u64,
    ) -> Io<'a, Result<ForgePr, ForgeError>> {
        Box::pin(pull_request_with(repo_id, number, move |path| async move {
            self.get(token, &path).await
        }))
    }
}

/// Resolves `secret_ref` and stores token and provenance as one vault record; errors never echo the reference or token.
pub async fn provision_token(
    daemon: &crate::daemon::AkortDaemon,
    secret_ref: &SecretRef,
) -> Result<(), String> {
    let (source_kind, ref_spec) = match secret_ref {
        SecretRef::Env(name) if super::is_valid_env_name(name) => ("env", format!("env:{name}")),
        SecretRef::Env(_) => {
            return Err("github forge token env reference is not a valid variable name".into());
        }
        SecretRef::File(path) if super::is_valid_secret_path(path) => {
            ("file", format!("file:{path}"))
        }
        SecretRef::File(_) => {
            return Err(
                "github forge token file reference must be an absolute path without control characters"
                    .into(),
            );
        }
    };
    let unresolved = || {
        format!("github forge token {source_kind} source could not be resolved (value not shown)")
    };
    let token = match secret_ref {
        SecretRef::File(_) => {
            let secret_ref = secret_ref.clone();
            tokio::task::spawn_blocking(move || secret_ref::resolve(&secret_ref))
                .await
                .map_err(|_| unresolved())?
        }
        SecretRef::Env(_) => secret_ref::resolve(secret_ref),
    }
    .map_err(|_| unresolved())?;
    super::validate_token(&token)
        .map_err(|reason| format!("github forge token not provisioned: {reason}"))?;
    let vault = super::host_vault(daemon).ok_or_else(|| {
        "host credential vault is unavailable; cannot provision github forge token".to_owned()
    })?;
    let record = super::vault_record(&ref_spec, &token);
    vault
        .put(&super::token_key(GITHUB), record.as_bytes())
        .await
        .map_err(|_| {
            "github forge token not stored: credential vault write failed (detail not shown)"
                .to_owned()
        })?;
    tracing::info!(
        forge = GITHUB,
        source = source_kind,
        "provisioned forge credential"
    );
    Ok(())
}

/// The GitHub credential's provisioning state in the daemon's vault.
pub async fn credential_status(
    daemon: &crate::daemon::AkortDaemon,
) -> super::ForgeCredentialStatus {
    super::forge_credential_status(daemon, GITHUB).await
}
