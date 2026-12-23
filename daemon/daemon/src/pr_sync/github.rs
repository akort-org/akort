// SPDX-License-Identifier: AGPL-3.0-only
//! GitHub REST forge client over hyper-rustls with the public Web PKI roots.

use std::collections::BTreeMap;
use std::time::Duration as StdDuration;

use akort_proto::v1::{CheckStatus, FileChangeKind};
use bytes::Bytes;
use http::{HeaderValue, Method, Request, Uri, header};
use http_body_util::{BodyExt, Empty, Full, Limited};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use serde::Deserialize;

use super::{
    ForgeChangedFile, ForgeCheck, ForgeClient, ForgeError, ForgeHunk, ForgeMergeOutcome, ForgePr,
    ForgePrState, ForgeToken, GITHUB,
};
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
const FILE_PAGE_SIZE: usize = 100;
/// PR file pages read per observation.
pub const MAX_FILE_PAGES: usize = 10;
const MAX_CONFLICT_MESSAGE: usize = 200;

type HttpsClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// GitHub REST/GraphQL client; `repo_id` must be `owner/name`.
pub struct GithubClient {
    http: HttpsClient,
    base: String,
}

impl std::fmt::Debug for GithubClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubClient")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl Default for GithubClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Plain HTTP is allowed only to a loopback host, so a local mock forge never weakens production TLS.
fn loopback_http(base: &str) -> bool {
    let Ok(uri) = base.parse::<Uri>() else {
        return false;
    };
    uri.scheme_str() == Some("http")
        && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
        && matches!(uri.host(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

impl GithubClient {
    pub fn new() -> Self {
        Self::build(API.to_owned(), false)
    }

    /// A client against `base_url` (trailing `/` trimmed); only a loopback `http://` base skips TLS.
    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        let base = base_url.into().trim_end_matches('/').to_owned();
        let plain = loopback_http(&base);
        Self::build(base, plain)
    }

    fn build(base: String, plain: bool) -> Self {
        let (tls, _) = crate::harness::adapters::local_v1::tls_client_config(&[]);
        let builder = HttpsConnectorBuilder::new().with_tls_config(tls);
        let builder = if plain {
            builder.https_or_http()
        } else {
            builder.https_only()
        };
        let connector = builder.enable_http1().build();
        Self {
            http: Client::builder(TokioExecutor::new())
                .pool_timer(TokioTimer::new())
                .build(connector),
            base,
        }
    }

    /// One authenticated request; only a rate limit is mapped, so callers can read any other status.
    async fn send_raw(
        &self,
        method: Method,
        token: &ForgeToken,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<(u16, Bytes), ForgeError> {
        let uri: Uri = format!("{}{path}", self.base)
            .parse()
            .map_err(|_| ForgeError::Transient("invalid forge URI".into()))?;
        let mut builder = authorized(Request::builder().method(method).uri(uri), token)?;
        let payload = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Bytes::from(value.to_string())
            }
            None => Bytes::new(),
        };
        let request = builder
            .body(Full::new(payload))
            .map_err(|_| ForgeError::Transient("invalid forge request".into()))?;
        let response = tokio::time::timeout(REQUEST_TIMEOUT, self.http.request(request))
            .await
            .map_err(|_| ForgeError::Transient("request timed out".into()))?
            .map_err(|_| ForgeError::Transient("connection failed".into()))?;
        let status = response.status().as_u16();
        if let Some(limited) = super::rate_limited(status, response.headers()) {
            return Err(limited);
        }
        let body = read_body(response.into_body(), BODY_TIMEOUT).await?;
        Ok((status, body))
    }

    /// An authenticated JSON request whose non-2xx statuses map to [`ForgeError`]s.
    pub async fn send_json(
        &self,
        method: Method,
        token: &ForgeToken,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<(u16, Bytes), ForgeError> {
        let (status, bytes) = self.send_raw(method, token, path, body).await?;
        match status {
            200..=299 => Ok((status, bytes)),
            401 | 403 => Err(ForgeError::Unauthorized),
            404 => Err(ForgeError::NotFound),
            409 | 422 => Err(ForgeError::Conflict(conflict_message(&bytes, token))),
            other => Err(ForgeError::Transient(format!("HTTP {other}"))),
        }
    }

    async fn get(&self, token: &ForgeToken, path: &str) -> Result<Bytes, ForgeError> {
        self.send_json(Method::GET, token, path, None)
            .await
            .map(|(_, body)| body)
    }

    /// A GraphQL mutation; a response carrying `errors` fails with the first error's kind.
    async fn graphql(
        &self,
        token: &ForgeToken,
        query: &str,
        variables: serde_json::Value,
    ) -> Result<(), ForgeError> {
        let body = serde_json::json!({ "query": query, "variables": variables });
        let (_, bytes) = self
            .send_json(Method::POST, token, "/graphql", Some(body))
            .await?;
        graphql_outcome(&bytes, token)
    }

    pub async fn reply_to_review_thread(
        &self,
        token: &ForgeToken,
        repo_id: &str,
        number: u64,
        thread_id: &str,
        body: &str,
    ) -> Result<(), ForgeError> {
        if !super::repo::valid_repo(repo_id) || thread_id.is_empty() {
            return Err(ForgeError::NotFound);
        }
        if thread_id.bytes().all(|b| b.is_ascii_digit()) {
            let path = format!("/repos/{repo_id}/pulls/{number}/comments/{thread_id}/replies");
            self.send_json(
                Method::POST,
                token,
                &path,
                Some(serde_json::json!({ "body": body })),
            )
            .await?;
            return Ok(());
        }
        self.graphql(
            token,
            "mutation($thread: ID!, $body: String!) { addPullRequestReviewThreadReply(input: {pullRequestReviewThreadId: $thread, body: $body}) { comment { id } } }",
            serde_json::json!({ "thread": thread_id, "body": body }),
        )
        .await
    }

    pub async fn resolve_review_thread(
        &self,
        token: &ForgeToken,
        repo_id: &str,
        _number: u64,
        thread_id: &str,
        resolved: bool,
    ) -> Result<(), ForgeError> {
        if !super::repo::valid_repo(repo_id) || thread_id.is_empty() {
            return Err(ForgeError::NotFound);
        }
        let query = if resolved {
            "mutation($thread: ID!) { resolveReviewThread(input: {threadId: $thread}) { thread { id } } }"
        } else {
            "mutation($thread: ID!) { unresolveReviewThread(input: {threadId: $thread}) { thread { id } } }"
        };
        self.graphql(token, query, serde_json::json!({ "thread": thread_id }))
            .await
    }

    /// Approves exactly `head_sha`; GitHub refuses a review whose `commit_id` is not on the PR.
    pub async fn approve_pr(
        &self,
        token: &ForgeToken,
        repo_id: &str,
        number: u64,
        head_sha: &str,
    ) -> Result<(), ForgeError> {
        if !super::repo::valid_repo(repo_id) || !hex_sha(head_sha) {
            return Err(ForgeError::NotFound);
        }
        let path = format!("/repos/{repo_id}/pulls/{number}/reviews");
        let body = serde_json::json!({ "commit_id": head_sha, "event": "APPROVE" });
        self.send_json(Method::POST, token, &path, Some(body))
            .await
            .map(|_| ())
    }

    /// Squash-merges only while the PR head is `head_sha`; a stale head never merges.
    pub async fn merge_pr(
        &self,
        token: &ForgeToken,
        repo_id: &str,
        number: u64,
        head_sha: &str,
    ) -> Result<ForgeMergeOutcome, ForgeError> {
        if !super::repo::valid_repo(repo_id) || !hex_sha(head_sha) {
            return Err(ForgeError::NotFound);
        }
        let path = format!("/repos/{repo_id}/pulls/{number}/merge");
        let body = serde_json::json!({ "sha": head_sha, "merge_method": "squash" });
        let (status, _) = self.send_raw(Method::PUT, token, &path, Some(body)).await?;
        match status {
            200 | 201 => Ok(ForgeMergeOutcome::Merged),
            202 => Ok(ForgeMergeOutcome::Queued),
            409 => Err(ForgeError::Conflict(
                "head sha mismatch or merge conflict".into(),
            )),
            405 => {
                let observed = self.pull_request(token, repo_id, number).await?;
                if observed.state == ForgePrState::Merged && observed.head_sha == head_sha {
                    Ok(ForgeMergeOutcome::Merged)
                } else {
                    Err(ForgeError::Conflict("pull request is not mergeable".into()))
                }
            }
            422 => Err(ForgeError::Conflict("pull request merge rejected".into())),
            401 | 403 => Err(ForgeError::Unauthorized),
            404 => Err(ForgeError::NotFound),
            other => Err(ForgeError::Transient(format!("HTTP {other}"))),
        }
    }
}

/// Adds the GitHub headers; the bearer header is marked sensitive so `Debug` never prints it.
fn authorized(
    builder: http::request::Builder,
    token: &ForgeToken,
) -> Result<http::request::Builder, ForgeError> {
    let mut auth = HeaderValue::try_from(format!("Bearer {}", token.expose()))
        .map_err(|_| ForgeError::Unauthorized)?;
    auth.set_sensitive(true);
    Ok(builder
        .header(header::AUTHORIZATION, auth)
        .header(header::ACCEPT, "application/vnd.github+json")
        .header(header::USER_AGENT, "akort-pr-sync")
        .header("x-github-api-version", "2022-11-28"))
}

/// A short printable forge message that never echoes the token.
fn safe_message(raw: &str, token: &ForgeToken) -> Option<String> {
    let printable: String = raw.chars().filter(|c| !c.is_control()).collect();
    let secret = token.expose();
    if !secret.is_empty() && (raw.contains(secret) || printable.contains(secret)) {
        return None;
    }
    let text: String = printable.chars().take(MAX_CONFLICT_MESSAGE).collect();
    (!text.trim().is_empty()).then_some(text)
}

fn conflict_message(body: &[u8], token: &ForgeToken) -> String {
    #[derive(Deserialize)]
    struct Message {
        message: String,
    }
    serde_json::from_slice::<Message>(body)
        .ok()
        .and_then(|m| safe_message(&m.message, token))
        .unwrap_or_else(|| "forge rejected the request".into())
}

fn graphql_outcome(body: &[u8], token: &ForgeToken) -> Result<(), ForgeError> {
    #[derive(Deserialize)]
    struct Response {
        #[serde(default)]
        errors: Vec<GraphqlError>,
    }
    #[derive(Deserialize)]
    struct GraphqlError {
        #[serde(default, rename = "type")]
        kind: Option<String>,
        #[serde(default)]
        message: String,
    }
    let response: Response = json(body)?;
    let Some(first) = response.errors.first() else {
        return Ok(());
    };
    Err(match first.kind.as_deref() {
        Some("NOT_FOUND") => ForgeError::NotFound,
        Some("FORBIDDEN") => ForgeError::Unauthorized,
        Some("RATE_LIMITED") => ForgeError::RateLimited {
            after: None,
            until: None,
        },
        _ => ForgeError::Conflict(
            safe_message(&first.message, token)
                .unwrap_or_else(|| "forge rejected the request".into()),
        ),
    })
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

/// The authenticated PR request; its `Authorization` header is marked sensitive so `Debug` never prints it.
pub fn pull_request_request(
    token: &ForgeToken,
    repo: &str,
    number: u64,
) -> Result<Request<Empty<Bytes>>, ForgeError> {
    if !super::repo::valid_repo(repo) {
        return Err(ForgeError::NotFound);
    }
    let uri: Uri = format!("{API}/repos/{repo}/pulls/{number}")
        .parse()
        .map_err(|_| ForgeError::Transient("invalid forge URI".into()))?;
    authorized(Request::builder().method(Method::GET).uri(uri), token)?
        .body(Empty::new())
        .map_err(|_| ForgeError::Transient("invalid forge request".into()))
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

    fn pull_request_files<'a>(
        &'a self,
        token: &'a ForgeToken,
        repo_id: &'a str,
        number: u64,
    ) -> Io<'a, Result<Option<Vec<ForgeChangedFile>>, ForgeError>> {
        Box::pin(async move {
            pull_request_files_with(repo_id, number, move |path| async move {
                self.get(token, &path).await
            })
            .await
            .map(Some)
        })
    }

    fn reply_to_review_thread<'a>(
        &'a self,
        token: &'a ForgeToken,
        repo_id: &'a str,
        number: u64,
        thread_id: &'a str,
        body: &'a str,
    ) -> Io<'a, Result<(), ForgeError>> {
        Box::pin(GithubClient::reply_to_review_thread(
            self, token, repo_id, number, thread_id, body,
        ))
    }

    fn resolve_review_thread<'a>(
        &'a self,
        token: &'a ForgeToken,
        repo_id: &'a str,
        number: u64,
        thread_id: &'a str,
        resolved: bool,
    ) -> Io<'a, Result<(), ForgeError>> {
        Box::pin(GithubClient::resolve_review_thread(
            self, token, repo_id, number, thread_id, resolved,
        ))
    }

    fn approve_pr<'a>(
        &'a self,
        token: &'a ForgeToken,
        repo_id: &'a str,
        number: u64,
        head_sha: &'a str,
    ) -> Io<'a, Result<(), ForgeError>> {
        Box::pin(GithubClient::approve_pr(
            self, token, repo_id, number, head_sha,
        ))
    }

    fn merge_pr<'a>(
        &'a self,
        token: &'a ForgeToken,
        repo_id: &'a str,
        number: u64,
        head_sha: &'a str,
    ) -> Io<'a, Result<ForgeMergeOutcome, ForgeError>> {
        Box::pin(GithubClient::merge_pr(
            self, token, repo_id, number, head_sha,
        ))
    }
}

#[derive(Deserialize)]
struct FileJson {
    filename: String,
    #[serde(default)]
    previous_filename: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    additions: u64,
    #[serde(default)]
    deletions: u64,
    #[serde(default)]
    patch: Option<String>,
}

fn change_kind(status: &str) -> FileChangeKind {
    match status {
        "added" => FileChangeKind::Added,
        "removed" => FileChangeKind::Deleted,
        "renamed" => FileChangeKind::Renamed,
        _ => FileChangeKind::Modified,
    }
}

/// Every changed file of the PR up to [`MAX_FILE_PAGES`] pages, with each file's patch split into hunks.
pub async fn pull_request_files_with<F, Fut>(
    repo_id: &str,
    number: u64,
    fetch: F,
) -> Result<Vec<ForgeChangedFile>, ForgeError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Bytes, ForgeError>>,
{
    if !super::repo::valid_repo(repo_id) {
        return Err(ForgeError::NotFound);
    }
    let mut files = Vec::new();
    for page in 1..=MAX_FILE_PAGES {
        let path =
            format!("/repos/{repo_id}/pulls/{number}/files?per_page={FILE_PAGE_SIZE}&page={page}");
        let batch: Vec<FileJson> = json(&fetch(path).await?)?;
        let short = batch.len() < FILE_PAGE_SIZE;
        files.extend(batch.into_iter().map(|file| {
            ForgeChangedFile {
                hunks: file
                    .patch
                    .as_deref()
                    .map(parse_unified_patch)
                    .unwrap_or_default(),
                change_kind: change_kind(&file.status),
                old_path: file.previous_filename.filter(|old| !old.is_empty()),
                path: file.filename,
                additions: file.additions,
                deletions: file.deletions,
            }
        }));
        if short {
            return Ok(files);
        }
    }
    tracing::warn!(
        forge = GITHUB,
        pages = MAX_FILE_PAGES,
        "PR file list truncated at the page cap"
    );
    Ok(files)
}

/// `-a[,b] +c[,d]` of a hunk header; an omitted count is 1 per the unified diff format.
fn hunk_header(line: &str) -> Option<(u32, u32, u32, u32)> {
    let rest = line.strip_prefix("@@ ")?;
    let (ranges, _) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(' ')?;
    let range = |raw: &str, sign: char| -> Option<(u32, u32)> {
        let raw = raw.strip_prefix(sign)?;
        match raw.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((raw.parse().ok()?, 1)),
        }
    };
    let (old_start, old_lines) = range(old, '-')?;
    let (new_start, new_lines) = range(new, '+')?;
    Some((old_start, old_lines, new_start, new_lines))
}

/// Splits a unified patch into hunks; each body runs from its `@@` header to the next header or EOF.
pub fn parse_unified_patch(patch: &str) -> Vec<ForgeHunk> {
    let mut hunks: Vec<ForgeHunk> = Vec::new();
    for line in patch.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        if let Some((old_start, old_lines, new_start, new_lines)) = hunk_header(bare) {
            hunks.push(ForgeHunk {
                old_start,
                old_lines,
                new_start,
                new_lines,
                body: String::new(),
            });
        }
        if let Some(hunk) = hunks.last_mut() {
            hunk.body.push_str(line);
        }
    }
    hunks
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn loopback_http_rejects_userinfo_and_remote_hosts() {
        for base in [
            "http://127.0.0.1:80@evil.com",
            "http://localhost@evil.com",
            "http://[::1]@evil.com",
            "http://evil.com",
            "http://localhost.evil.com",
            "https://127.0.0.1:8080",
        ] {
            assert!(!loopback_http(base), "{base}");
        }
        for base in [
            "http://127.0.0.1:8080",
            "http://localhost:3000",
            "http://[::1]:9000",
            "http://127.0.0.1",
        ] {
            assert!(loopback_http(base), "{base}");
        }
    }

    #[test]
    fn safe_message_drops_token_straddling_truncation_boundary() {
        let token = ForgeToken::new("ghp_SECRETvalue");
        let raw = format!("{}{}", "x".repeat(MAX_CONFLICT_MESSAGE - 4), token.expose());
        assert_eq!(safe_message(&raw, &token), None);
        assert_eq!(
            safe_message("merge blocked", &token).as_deref(),
            Some("merge blocked")
        );
    }

    #[test]
    fn hunk_headers_default_omitted_counts_to_one() {
        let hunks = parse_unified_patch("@@ -3 +4 @@ fn x()\n-a\n+b\n");
        assert_eq!(
            hunks,
            vec![ForgeHunk {
                old_start: 3,
                old_lines: 1,
                new_start: 4,
                new_lines: 1,
                body: "@@ -3 +4 @@ fn x()\n-a\n+b\n".into(),
            }]
        );
    }

    #[test]
    fn multi_hunk_patches_split_at_each_header() {
        let patch = "@@ -1,2 +1,3 @@\n a\n+b\n c\n@@ -10,0 +11,2 @@\n+d\n+e";
        let hunks = parse_unified_patch(patch);
        assert_eq!(hunks.len(), 2);
        assert_eq!(
            (
                hunks[0].old_start,
                hunks[0].old_lines,
                hunks[0].new_start,
                hunks[0].new_lines
            ),
            (1, 2, 1, 3)
        );
        assert_eq!(hunks[0].body, "@@ -1,2 +1,3 @@\n a\n+b\n c\n");
        assert_eq!(
            (
                hunks[1].old_start,
                hunks[1].old_lines,
                hunks[1].new_start,
                hunks[1].new_lines
            ),
            (10, 0, 11, 2)
        );
        assert_eq!(hunks[1].body, "@@ -10,0 +11,2 @@\n+d\n+e");
        assert_eq!(format!("{}{}", hunks[0].body, hunks[1].body), patch);
    }

    #[test]
    fn empty_or_headerless_patches_have_no_hunks() {
        assert!(parse_unified_patch("").is_empty());
        assert!(parse_unified_patch("Binary files differ\n").is_empty());
        assert!(parse_unified_patch("@@ junk @@\n+x\n").is_empty());
    }

    #[tokio::test]
    async fn file_listing_maps_status_and_paths() {
        let page = br#"[
            {"filename":"new.rs","status":"added","additions":2,"deletions":0,"patch":"@@ -0,0 +1,2 @@\n+a\n+b"},
            {"filename":"gone.rs","status":"removed","additions":0,"deletions":1,"patch":"@@ -1 +0,0 @@\n-a"},
            {"filename":"to.rs","previous_filename":"from.rs","status":"renamed","additions":0,"deletions":0},
            {"filename":"m.rs","status":"changed","additions":1,"deletions":1}
        ]"#;
        let files = pull_request_files_with("o/r", 7, |path: String| async move {
            assert!(
                path.starts_with("/repos/o/r/pulls/7/files?per_page=100&page=1"),
                "{path}"
            );
            Ok(Bytes::from_static(page))
        })
        .await
        .unwrap();
        let kinds: Vec<_> = files
            .iter()
            .map(|f| (f.path.as_str(), f.change_kind))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("new.rs", FileChangeKind::Added),
                ("gone.rs", FileChangeKind::Deleted),
                ("to.rs", FileChangeKind::Renamed),
                ("m.rs", FileChangeKind::Modified),
            ]
        );
        assert_eq!(files[0].hunks[0].new_lines, 2);
        assert_eq!(files[1].hunks[0].new_lines, 0);
        assert_eq!(files[2].old_path.as_deref(), Some("from.rs"));
        assert!(files[2].hunks.is_empty());
    }

    #[test]
    fn only_loopback_bases_may_skip_tls() {
        for ok in [
            "http://127.0.0.1:8080",
            "http://localhost",
            "http://[::1]:9/x",
        ] {
            assert!(loopback_http(ok), "{ok}");
        }
        for bad in [
            "https://127.0.0.1",
            "http://127.0.0.1.evil.com",
            "http://localhost.evil.com",
            "http://example.com",
        ] {
            assert!(!loopback_http(bad), "{bad}");
        }
    }

    /// Serves one canned HTTP response per connection, in order, and records each request head.
    async fn mock(
        responses: Vec<(u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 16 * 1024];
                let n = socket.read(&mut buf).await.unwrap();
                seen.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                let reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            seen
        });
        (base, task)
    }

    const SHA: &str = "b21a4dc";

    #[tokio::test]
    async fn merge_maps_statuses_and_binds_the_head() {
        let token = ForgeToken::new("ghp_MOCKtoken");
        for (status, expected) in [
            (200, Ok(ForgeMergeOutcome::Merged)),
            (202, Ok(ForgeMergeOutcome::Queued)),
            (
                409,
                Err(ForgeError::Conflict(
                    "head sha mismatch or merge conflict".into(),
                )),
            ),
            (
                422,
                Err(ForgeError::Conflict("pull request merge rejected".into())),
            ),
            (502, Err(ForgeError::Transient("HTTP 502".into()))),
        ] {
            let (base, server) = mock(vec![(status, "{}")]).await;
            let client = GithubClient::with_base_url(format!("{base}/"));
            assert_eq!(
                client.merge_pr(&token, "o/r", 5, SHA).await,
                expected,
                "{status}"
            );
            let request = &server.await.unwrap()[0];
            assert!(
                request.starts_with("PUT /repos/o/r/pulls/5/merge "),
                "{request}"
            );
            assert!(request.contains(r#""sha":"b21a4dc""#), "{request}");
            assert!(request.contains(r#""merge_method":"squash""#), "{request}");
        }
        assert_eq!(
            GithubClient::with_base_url("http://127.0.0.1:1")
                .merge_pr(&token, "o/r", 5, "not-hex")
                .await,
            Err(ForgeError::NotFound)
        );
    }

    #[tokio::test]
    async fn a_not_allowed_merge_is_merged_only_when_the_forge_merged_that_head() {
        let token = ForgeToken::new("ghp_MOCKtoken");
        let merged = r#"{"state":"closed","merged":true,"head":{"sha":"b21a4dc"}}"#;
        let checks = r#"{"total_count":0,"check_runs":[]}"#;
        let (base, _server) = mock(vec![(405, "{}"), (200, merged), (200, checks)]).await;
        let client = GithubClient::with_base_url(base);
        assert_eq!(
            client.merge_pr(&token, "o/r", 5, SHA).await,
            Ok(ForgeMergeOutcome::Merged)
        );

        let open = r#"{"state":"open","merged":false,"head":{"sha":"b21a4dc"}}"#;
        let (base, _server) = mock(vec![(405, "{}"), (200, open), (200, checks)]).await;
        let client = GithubClient::with_base_url(base);
        assert_eq!(
            client.merge_pr(&token, "o/r", 5, SHA).await,
            Err(ForgeError::Conflict("pull request is not mergeable".into()))
        );
    }

    #[tokio::test]
    async fn writes_route_by_thread_id_and_never_echo_the_token() {
        let token = ForgeToken::new("ghp_MOCKtoken");
        let (base, server) = mock(vec![
            (201, "{}"),
            (200, r#"{"data":{}}"#),
            (
                200,
                r#"{"errors":[{"type":"NOT_FOUND","message":"no thread"}]}"#,
            ),
            (422, r#"{"message":"bad ghp_MOCKtoken"}"#),
            (401, "{}"),
        ])
        .await;
        let client = GithubClient::with_base_url(base);
        client
            .reply_to_review_thread(&token, "o/r", 5, "123", "thanks")
            .await
            .unwrap();
        client
            .reply_to_review_thread(&token, "o/r", 5, "PRRT_abc", "thanks")
            .await
            .unwrap();
        assert_eq!(
            client
                .resolve_review_thread(&token, "o/r", 5, "PRRT_abc", true)
                .await,
            Err(ForgeError::NotFound)
        );
        let refused = client.approve_pr(&token, "o/r", 5, SHA).await.unwrap_err();
        assert!(
            matches!(&refused, ForgeError::Conflict(m) if !m.contains("ghp_")),
            "{refused:?}"
        );
        assert_eq!(
            client
                .resolve_review_thread(&token, "o/r", 5, "PRRT_abc", false)
                .await,
            Err(ForgeError::Unauthorized)
        );
        let seen = server.await.unwrap();
        assert!(seen[0].starts_with("POST /repos/o/r/pulls/5/comments/123/replies "));
        assert!(
            seen[1].starts_with("POST /graphql ")
                && seen[1].contains("addPullRequestReviewThreadReply")
        );
        assert!(seen[2].contains("resolveReviewThread"));
        assert!(
            seen[3].starts_with("POST /repos/o/r/pulls/5/reviews ")
                && seen[3].contains(r#""event":"APPROVE""#)
        );
        assert!(seen[4].contains("unresolveReviewThread"));
        assert!(seen.iter().all(|r| {
            r.to_ascii_lowercase()
                .contains("authorization: bearer ghp_mocktoken")
        }));
        assert_eq!(
            client
                .reply_to_review_thread(&token, "o/r", 5, "", "x")
                .await,
            Err(ForgeError::NotFound)
        );
    }
}
