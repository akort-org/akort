// SPDX-License-Identifier: AGPL-3.0-only
//! H4 PR forge sync: polls forge PR status/checks and settles merged pull requests.

pub mod github;
pub mod repo;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use akort_proto::v1::{self, CheckStatus, IssueCode};
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use rand::Rng;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tonic::Status;
use zeroize::Zeroizing;

use crate::Io;
use crate::clock::ts;
use crate::daemon::AkortDaemon;
use crate::error::{Rejection, issue, not_found};
use crate::mesh::SecretVault;
use crate::mission::bump;
use crate::plan_engine::pipelining::{gate, hooks};
use crate::plan_engine::review_gates::{lane_blockers, lane_pr};
use crate::state::ref_id;
use crate::storage::Tx;

pub const BASE_BACKOFF: Duration = Duration::seconds(30);
pub const MAX_BACKOFF: Duration = Duration::minutes(30);
/// GitHub asks clients to wait at least a minute after a secondary rate limit without `Retry-After`.
pub const SECONDARY_LIMIT_FLOOR: Duration = Duration::seconds(60);
pub const MIN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
pub const GITHUB: &str = "github";

/// The secret-vault key holding a forge's API token.
pub fn token_key(forge_key: &str) -> String {
    format!("forge:{forge_key}")
}

/// The `PrCheck` key of `(pr_id, name)`; length-prefixed so it is injective and disjoint from [`legacy_check_id`].
pub fn check_id(pr_id: &str, name: &str) -> String {
    format!("check:v2:{}:{pr_id}:{name}", pr_id.len())
}

/// The pre-F330 key, ambiguous when `pr_id` or `name` contains `-`; only re-keyed, never written.
pub fn legacy_check_id(pr_id: &str, name: &str) -> String {
    format!("check-{pr_id}-{name}")
}

/// Where a provisioned forge credential came from; never the secret itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeCredentialSource {
    Env(String),
    File(String),
    /// A token in the vault without a recorded reference.
    Vault,
}

/// A forge credential's provisioning state, safe to show in Settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeCredentialStatus {
    VaultUnavailable,
    NotProvisioned,
    Provisioned {
        forge: String,
        source: ForgeCredentialSource,
    },
    VaultError(String),
}

impl ForgeCredentialStatus {
    pub fn is_provisioned(&self) -> bool {
        matches!(self, Self::Provisioned { .. })
    }

    pub fn source_ref(&self) -> Option<crate::state::SecretRef> {
        match self {
            Self::Provisioned {
                source: ForgeCredentialSource::Env(name),
                ..
            } => Some(crate::state::SecretRef::Env(name.clone())),
            Self::Provisioned {
                source: ForgeCredentialSource::File(path),
                ..
            } => Some(crate::state::SecretRef::File(path.clone())),
            _ => None,
        }
    }
}

/// A portable environment variable name: ASCII alphanumerics or `_`, not starting with a digit.
pub fn is_valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A token usable as a bearer credential: non-empty visible ASCII, which is always a valid header value; the reason never carries token bytes.
pub fn validate_token(raw: &str) -> Result<(), &'static str> {
    if raw.is_empty() {
        return Err("token is empty");
    }
    if !raw.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("token must be visible ASCII without whitespace or control characters");
    }
    Ok(())
}

/// An absolute secret-file path without control characters.
pub fn is_valid_secret_path(path: &str) -> bool {
    path.starts_with('/') && !path.chars().any(char::is_control)
}

/// Header of a provisioned vault record; a bare token can never start with it because tokens hold no newline.
const RECORD_V1: &str = "akort-forge-v1\n";

/// The single vault record of a provisioned token: version header, non-secret provenance, token.
pub(crate) fn vault_record(ref_spec: &str, token: &str) -> Zeroizing<String> {
    Zeroizing::new(format!("{RECORD_V1}{ref_spec}\n{token}"))
}

fn parse_ref_spec(spec: &str) -> Option<ForgeCredentialSource> {
    match spec.split_once(':')? {
        ("env", name) if is_valid_env_name(name) => {
            Some(ForgeCredentialSource::Env(name.to_owned()))
        }
        ("file", path) if is_valid_secret_path(path) => {
            Some(ForgeCredentialSource::File(path.to_owned()))
        }
        _ => None,
    }
}

/// A vault record as its token and source: a v1 record must parse exactly, else a legacy bare token reads as `Vault`.
fn parse_vault_record(bytes: &[u8]) -> Option<(ForgeToken, ForgeCredentialSource)> {
    let text = std::str::from_utf8(bytes).ok()?;
    if let Some(record) = text.strip_prefix(RECORD_V1) {
        let (spec, token) = record.split_once('\n')?;
        let source = parse_ref_spec(spec)?;
        validate_token(token).ok()?;
        return Some((ForgeToken::new(token), source));
    }
    let token = text.trim_end_matches(['\r', '\n']);
    validate_token(token).ok()?;
    Some((ForgeToken::new(token), ForgeCredentialSource::Vault))
}

async fn credential_status_in_vault(
    vault: &dyn SecretVault,
    forge_key: &str,
) -> ForgeCredentialStatus {
    match vault.get(&token_key(forge_key)).await {
        Ok(record) => match record
            .as_deref()
            .and_then(|bytes| parse_vault_record(bytes))
        {
            Some((_, source)) => ForgeCredentialStatus::Provisioned {
                forge: forge_key.to_owned(),
                source,
            },
            None => ForgeCredentialStatus::NotProvisioned,
        },
        Err(_) => ForgeCredentialStatus::VaultError("credential vault read failed".into()),
    }
}

/// The provisioning state of `forge_key` in the daemon's credential vault.
pub async fn forge_credential_status(
    daemon: &AkortDaemon,
    forge_key: &str,
) -> ForgeCredentialStatus {
    match host_vault(daemon) {
        Some(vault) => credential_status_in_vault(vault.as_ref(), forge_key).await,
        None => ForgeCredentialStatus::VaultUnavailable,
    }
}

/// A forge API token; never printed, zeroized on drop.
pub struct ForgeToken(Zeroizing<String>);

impl ForgeToken {
    pub fn new(token: impl Into<String>) -> Self {
        Self(Zeroizing::new(token.into()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ForgeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ForgeToken(<redacted>)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgePrState {
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeCheck {
    pub name: String,
    pub status: CheckStatus,
}

/// One forge observation of a PR; `head_sha` is the merged head when `state` is `Merged`, and `checks` fails alone when only the check request did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgePr {
    pub state: ForgePrState,
    pub head_sha: String,
    pub checks: Result<Vec<ForgeCheck>, ForgeError>,
}

/// Forge failures; variants never carry request headers or credentials.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ForgeError {
    /// `after` counts from the response (`Retry-After` seconds); `until` is absolute (an HTTP date or an exhausted reset).
    #[error("forge rate limit")]
    RateLimited {
        after: Option<Duration>,
        until: Option<DateTime<Utc>>,
    },
    #[error("forge credential rejected")]
    Unauthorized,
    #[error("pull request not found on the forge")]
    NotFound,
    #[error("forge request failed: {0}")]
    Transient(String),
    /// The forge refused this write for this PR (stale head, merge conflict, validation); retrying unchanged cannot succeed.
    #[error("forge refused the request: {0}")]
    Conflict(String),
}

/// One unified-diff hunk; `body` runs from its `@@` header through its last line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeHunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeChangedFile {
    pub path: String,
    pub old_path: Option<String>,
    pub change_kind: v1::FileChangeKind,
    pub additions: u64,
    pub deletions: u64,
    pub hunks: Vec<ForgeHunk>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeMergeOutcome {
    Merged,
    /// The forge accepted the merge into its own queue; it settles later.
    Queued,
}

fn write_unsupported<'a, T: Send + 'a>() -> Io<'a, Result<T, ForgeError>> {
    Box::pin(async { Err(ForgeError::Transient("forge write unsupported".into())) })
}

/// The adapter boundary to a forge's PR API; every method past `pull_request` defaults to a no-op read or a retryable write failure.
pub trait ForgeClient: Send + Sync {
    fn pull_request<'a>(
        &'a self,
        token: &'a ForgeToken,
        repo_id: &'a str,
        number: u64,
    ) -> Io<'a, Result<ForgePr, ForgeError>>;

    /// `Ok(None)` means the client cannot list files, so the stored projection is kept.
    fn pull_request_files<'a>(
        &'a self,
        _token: &'a ForgeToken,
        _repo_id: &'a str,
        _number: u64,
    ) -> Io<'a, Result<Option<Vec<ForgeChangedFile>>, ForgeError>> {
        Box::pin(async { Ok(None) })
    }

    fn reply_to_review_thread<'a>(
        &'a self,
        _token: &'a ForgeToken,
        _repo_id: &'a str,
        _number: u64,
        _thread_id: &'a str,
        _body: &'a str,
    ) -> Io<'a, Result<(), ForgeError>> {
        write_unsupported()
    }

    fn resolve_review_thread<'a>(
        &'a self,
        _token: &'a ForgeToken,
        _repo_id: &'a str,
        _number: u64,
        _thread_id: &'a str,
        _resolved: bool,
    ) -> Io<'a, Result<(), ForgeError>> {
        write_unsupported()
    }

    fn approve_pr<'a>(
        &'a self,
        _token: &'a ForgeToken,
        _repo_id: &'a str,
        _number: u64,
        _head_sha: &'a str,
    ) -> Io<'a, Result<(), ForgeError>> {
        write_unsupported()
    }

    fn merge_pr<'a>(
        &'a self,
        _token: &'a ForgeToken,
        _repo_id: &'a str,
        _number: u64,
        _head_sha: &'a str,
    ) -> Io<'a, Result<ForgeMergeOutcome, ForgeError>> {
        write_unsupported()
    }
}

/// The rate limit a response signals, with every hint it carries: `Retry-After` (seconds or a date) and an exhausted `X-RateLimit-Reset`.
pub fn rate_limited(status: u16, headers: &http::HeaderMap) -> Option<ForgeError> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if !matches!(status, 403 | 429) {
        return None;
    }
    let retry = header("retry-after").map(str::trim);
    let after = retry
        .and_then(|v| v.parse::<i64>().ok())
        .map(|secs| Duration::seconds(secs.clamp(0, 86_400)));
    let retry_at = retry
        .and_then(|v| DateTime::parse_from_rfc2822(v).ok())
        .map(|at| at.to_utc());
    let exhausted = header("x-ratelimit-remaining").is_some_and(|v| v.trim() == "0");
    let reset = header("x-ratelimit-reset")
        .filter(|_| exhausted)
        .and_then(|v| v.trim().parse::<i64>().ok())
        .and_then(|secs| DateTime::from_timestamp(secs, 0));
    let limited = status == 429 || retry.is_some() || exhausted;
    limited.then(|| ForgeError::RateLimited {
        after,
        until: retry_at.max(reset),
    })
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RunReport {
    pub polled: usize,
    pub merged: Vec<String>,
    pub deferred: usize,
    pub failed: usize,
    pub unresolved: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observed {
    /// The PR was unlinked, unwatched or relinked while the forge answered.
    Gone,
    Open,
    Merged {
        newly: bool,
    },
}

/// Applies one observation against the PR row as it stands now; `run_once` instead fences against the row and repo root it polled for.
pub async fn observe(daemon: &AkortDaemon, pr_id: &str, pr: &ForgePr) -> Result<Observed, Status> {
    observe_with_files(daemon, pr_id, pr, None).await
}

/// [`observe`] that also replaces the PR's changed-file projection with `files` in the same transaction.
pub async fn observe_with_files(
    daemon: &AkortDaemon,
    pr_id: &str,
    pr: &ForgePr,
    files: Option<&[ForgeChangedFile]>,
) -> Result<Observed, Status> {
    let id = pr_id.to_owned();
    let target = daemon
        .host(move |tx| {
            let Some(pr) = tx.get::<v1::PullRequest>(&id) else {
                return Ok(None);
            };
            Ok(Some(Target {
                cursor: write_cursor(tx.sql, &id)?,
                pr_id: id,
                pr: pr.clone(),
                project_id: None,
                root: None,
            }))
        })
        .await?
        .map_err(crate::error::issue_status)?;
    match target {
        Some(target) => observe_target(daemon, target, pr, files.map(<[_]>::to_vec)).await,
        None => Ok(Observed::Gone),
    }
}

async fn observe_target(
    daemon: &AkortDaemon,
    target: Target,
    pr: &ForgePr,
    files: Option<Vec<ForgeChangedFile>>,
) -> Result<Observed, Status> {
    let pr = pr.clone();
    daemon
        .host(move |tx| {
            let observed = apply(tx, &target, &pr)?;
            if let (Some(files), false) = (files, observed == Observed::Gone) {
                let head = if pr.head_sha.is_empty() {
                    target.pr.head_sha.as_str()
                } else {
                    pr.head_sha.as_str()
                };
                sync_pr_files(tx, &target.pr_id, head, &files)?;
            }
            Ok(observed)
        })
        .await?
        .map_err(crate::error::issue_status)
}

/// `pr_changes` key: a bounded prefix of `pr_id` plus a digest of the full `(pr_id, path)`, so it fits 256 bytes for any path.
fn file_id(pr_id: &str, path: &str) -> String {
    let mut end = pr_id.len().min(64);
    while !pr_id.is_char_boundary(end) {
        end -= 1;
    }
    format!("file:{}:{}", &pr_id[..end], digest_hex(&[pr_id, path], 16))
}

fn digest_hex(parts: &[&str], len: usize) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let mut hex = hex::encode(hasher.finalize());
    hex.truncate(len);
    hex
}

fn sha256_prefixed(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

fn hunk_artifact_id(hunk_id: &str, head_sha: &str) -> String {
    format!("pr-hunk-{}", digest_hex(&[hunk_id, head_sha], 24))
}

fn change_kind_name(kind: v1::FileChangeKind) -> &'static str {
    match kind {
        v1::FileChangeKind::Added => "added",
        v1::FileChangeKind::Modified => "modified",
        v1::FileChangeKind::Deleted => "deleted",
        v1::FileChangeKind::Renamed => "renamed",
    }
}

fn sql_error(_: rusqlite::Error) -> Rejection {
    issue(IssueCode::Unsupported)
}

/// A projection row the stored `pr_changes`/`pr_hunks` would hold, compared before rewriting so an unchanged poll writes nothing.
#[derive(Debug, PartialEq, Eq)]
enum ProjectedRow {
    File(String, String, Option<String>, String, i64, i64, i64),
    Hunk(String, String, i64, i64, i64, i64, i64, String),
}

fn stored_projection(tx: &Tx, pr_id: &str) -> Result<Vec<ProjectedRow>, Rejection> {
    let mut out = Vec::new();
    let mut files = tx
        .sql
        .prepare(
            "SELECT file_id, path, old_path, change_kind, additions, deletions, hunk_count
             FROM pr_changes WHERE pr_id = ?1 ORDER BY path, file_id",
        )
        .map_err(sql_error)?;
    let rows = files
        .query_map(params![pr_id], |r| {
            Ok(ProjectedRow::File(
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(sql_error)?;
    out.extend(rows);
    let mut hunks = tx
        .sql
        .prepare(
            "SELECT hunk_id, file_id, ordinal, old_start, old_lines, new_start, new_lines, body_ref_id
             FROM pr_hunks WHERE pr_id = ?1 ORDER BY file_id, ordinal",
        )
        .map_err(sql_error)?;
    let rows = hunks
        .query_map(params![pr_id], |r| {
            Ok(ProjectedRow::Hunk(
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(sql_error)?;
    out.extend(rows);
    Ok(out)
}

fn hunk_artifact_ids(tx: &Tx, pr_id: &str) -> Result<Vec<String>, Rejection> {
    let mut stmt = tx
        .sql
        .prepare(
            "SELECT DISTINCT body_ref_id FROM pr_hunks WHERE pr_id = ?1 AND body_ref_kind = 'artifacts'",
        )
        .map_err(sql_error)?;
    stmt.query_map(params![pr_id], |row| row.get(0))
        .and_then(|rows| rows.collect())
        .map_err(sql_error)
}

/// A hunk-body artifact is ours to delete only if pr_sync minted it and no hunk or transcript still references it.
fn orphaned_hunk_artifact(tx: &Tx, artifact_id: &str) -> Result<bool, Rejection> {
    if !artifact_id.starts_with("pr-hunk-")
        || !tx
            .get::<v1::Artifact>(artifact_id)
            .is_some_and(|a| a.media_type == "text/x-diff")
    {
        return Ok(false);
    }
    let referenced: bool = tx
        .sql
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pr_hunks WHERE body_ref_kind = 'artifacts' AND body_ref_id = ?1)
                 OR EXISTS(SELECT 1 FROM transcript_attachments WHERE artifact_id = ?1)",
            params![artifact_id],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    Ok(!referenced)
}

/// Drops the PR's changed-file projection and the hunk bodies only it owned; returns each removed artifact's last revision.
fn drop_pr_files(tx: &mut Tx, pr_id: &str) -> Result<BTreeMap<String, u64>, Rejection> {
    let artifact_ids = hunk_artifact_ids(tx, pr_id)?;
    tx.sql
        .execute("DELETE FROM pr_hunks WHERE pr_id = ?1", params![pr_id])
        .map_err(sql_error)?;
    tx.sql
        .execute("DELETE FROM pr_changes WHERE pr_id = ?1", params![pr_id])
        .map_err(sql_error)?;
    let mut revisions = BTreeMap::new();
    for artifact_id in artifact_ids {
        if !orphaned_hunk_artifact(tx, &artifact_id)? {
            continue;
        }
        if let Some(artifact) = tx.remove::<v1::Artifact>(&artifact_id) {
            revisions.insert(
                artifact_id.clone(),
                crate::mission::revision(&artifact.r#ref),
            );
        }
        tx.remove::<v1::Chunk>(&format!("{artifact_id}/0"));
    }
    Ok(revisions)
}

/// Removes the PR's changed-file and hunk projection with its hunk-body artifacts, as an unlink must.
pub fn clear_pr_files(tx: &mut Tx, pr_id: &str) -> Result<(), Rejection> {
    drop_pr_files(tx, pr_id).map(|_| ())
}

/// A path the projection can hold (1..=4096 bytes).
fn storable_path(path: &str) -> bool {
    (1..=4096).contains(&path.len())
}

/// Replaces the PR's changed-file projection with `files` at `head_sha`; an identical projection writes nothing.
pub(crate) fn sync_pr_files(
    tx: &mut Tx,
    pr_id: &str,
    head_sha: &str,
    files: &[ForgeChangedFile],
) -> Result<(), Rejection> {
    let mut files: Vec<&ForgeChangedFile> =
        files.iter().filter(|f| storable_path(&f.path)).collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files.dedup_by(|a, b| a.path == b.path);
    let mut wanted = Vec::new();
    let mut hunk_rows = Vec::new();
    let mut bodies_current = true;
    for file in &files {
        let id = file_id(pr_id, &file.path);
        wanted.push(ProjectedRow::File(
            id.clone(),
            file.path.clone(),
            file.old_path.clone().filter(|old| storable_path(old)),
            change_kind_name(file.change_kind).to_owned(),
            i64::try_from(file.additions).unwrap_or(i64::MAX),
            i64::try_from(file.deletions).unwrap_or(i64::MAX),
            file.hunks.len() as i64,
        ));
        for (ordinal, hunk) in file.hunks.iter().enumerate() {
            let hunk_id = format!("{id}:h:{ordinal}");
            let artifact_id = if hunk.body.is_empty() {
                String::new()
            } else {
                let artifact_id = hunk_artifact_id(&hunk_id, head_sha);
                let digest = sha256_prefixed(hunk.body.as_bytes());
                bodies_current &= tx
                    .get::<v1::Artifact>(&artifact_id)
                    .is_some_and(|a| a.digest == digest);
                artifact_id
            };
            hunk_rows.push(ProjectedRow::Hunk(
                hunk_id,
                id.clone(),
                ordinal as i64,
                i64::from(hunk.old_start),
                i64::from(hunk.old_lines),
                i64::from(hunk.new_start),
                i64::from(hunk.new_lines),
                artifact_id,
            ));
        }
    }
    hunk_rows.sort_by(|a, b| match (a, b) {
        (ProjectedRow::Hunk(_, fa, oa, ..), ProjectedRow::Hunk(_, fb, ob, ..)) => {
            (fa, oa).cmp(&(fb, ob))
        }
        _ => std::cmp::Ordering::Equal,
    });
    wanted.append(&mut hunk_rows);
    if bodies_current && stored_projection(tx, pr_id)? == wanted {
        return Ok(());
    }
    let prior = drop_pr_files(tx, pr_id)?;
    let author = tx
        .get::<v1::PullRequest>(pr_id)
        .and_then(|pr| tx.internal_ref().nodes.get(&pr.lane_id))
        .map(|meta| meta.mission_id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| "host".to_owned());
    let now_ms = tx.now.timestamp_millis().max(0);
    for file in files {
        let id = file_id(pr_id, &file.path);
        tx.sql
            .execute(
                "INSERT INTO pr_changes (file_id, pr_id, path, old_path, change_kind, additions, deletions, hunk_count, revision, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9)",
                params![
                    id,
                    pr_id,
                    file.path,
                    file.old_path.as_deref().filter(|old| storable_path(old)),
                    change_kind_name(file.change_kind),
                    i64::try_from(file.additions).unwrap_or(i64::MAX),
                    i64::try_from(file.deletions).unwrap_or(i64::MAX),
                    file.hunks.len() as i64,
                    now_ms,
                ],
            )
            .map_err(sql_error)?;
        for (ordinal, hunk) in file.hunks.iter().enumerate() {
            let hunk_id = format!("{id}:h:{ordinal}");
            let (ref_kind, ref_id) = if hunk.body.is_empty() {
                ("", String::new())
            } else {
                let artifact_id = hunk_artifact_id(&hunk_id, head_sha);
                let revision = prior
                    .get(&artifact_id)
                    .copied()
                    .or_else(|| {
                        tx.get::<v1::Artifact>(&artifact_id)
                            .map(|a| crate::mission::revision(&a.r#ref))
                    })
                    .map_or(1, |rev| rev + 1);
                let bytes = hunk.body.as_bytes();
                let digest = sha256_prefixed(bytes);
                tx.put(v1::Artifact {
                    r#ref: Some(tx.make_ref("artifacts", &artifact_id, revision)),
                    source_revision: format!("{}@{head_sha}#{ordinal}", file.path),
                    digest: digest.clone(),
                    media_type: "text/x-diff".to_owned(),
                    size_bytes: bytes.len() as u64,
                    author_id: author.clone(),
                });
                let chunk_id = format!("{artifact_id}/0");
                tx.put(v1::Chunk {
                    r#ref: Some(tx.make_ref("chunks", &chunk_id, revision)),
                    ordinal: 0,
                    data: bytes.to_vec(),
                    digest,
                });
                ("artifacts", artifact_id)
            };
            tx.sql
                .execute(
                    "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, body_ref_kind, body_ref_id, revision, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 1, ?11)",
                    params![
                        hunk_id,
                        id,
                        pr_id,
                        ordinal as i64,
                        i64::from(hunk.old_start),
                        i64::from(hunk.old_lines),
                        i64::from(hunk.new_start),
                        i64::from(hunk.new_lines),
                        ref_kind,
                        ref_id,
                        now_ms,
                    ],
                )
                .map_err(sql_error)?;
        }
    }
    Ok(())
}

/// The ledger cursor of the PR row's last write; every put, including an unlink then relink that restores an identical row, advances it.
fn write_cursor(sql: &rusqlite::Connection, pr_id: &str) -> Result<Option<i64>, Rejection> {
    sql.query_row(
        "SELECT updated_cursor FROM entities WHERE kind = ?1 AND id = ?2",
        params![<v1::PullRequest as crate::state::Entity>::KIND, pr_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(|_| issue(IssueCode::Unsupported))
}

/// The PR row is unwritten since the poll began and, when its slug came from a remote, the project is still bound to that root.
fn still_current(tx: &Tx, target: &Target) -> Result<bool, Rejection> {
    if tx.get::<v1::PullRequest>(&target.pr_id) != Some(&target.pr)
        || !target.pr.watched
        || write_cursor(tx.sql, &target.pr_id)? != target.cursor
    {
        return Ok(false);
    }
    let (Some(project), Some(root)) = (&target.project_id, &target.root) else {
        return Ok(true);
    };
    let bound =
        crate::docs::bound_root(tx.sql, project).map_err(|_| issue(IssueCode::Unsupported))?;
    Ok(bound.as_ref() == Some(root))
}

/// Forge observation of a check result on a PR head (F330 seam: `pr_sync` owns all `PrCheck` read+upsert).
pub(crate) fn observe_check(
    tx: &mut Tx,
    pr_id: &str,
    name: &str,
    head_sha: &str,
    status: v1::CheckStatus,
) -> Result<(), Rejection> {
    let completed_at = matches!(
        status,
        CheckStatus::Success | CheckStatus::Failure | CheckStatus::Skipped | CheckStatus::Cancelled
    )
    .then(|| ts(tx.now));
    observe_check_with(tx, pr_id, name, head_sha, status, None, completed_at)
}

/// `observe_check` with explicit log and completion metadata, for fixture seeding.
pub(crate) fn observe_check_with(
    tx: &mut Tx,
    pr_id: &str,
    name: &str,
    head_sha: &str,
    status: v1::CheckStatus,
    log_ref: Option<v1::Ref>,
    completed_at: Option<prost_types::Timestamp>,
) -> Result<(), Rejection> {
    tx.get::<v1::PullRequest>(pr_id).ok_or_else(not_found)?;
    let id = check_id(pr_id, name);
    let owned = |row: &v1::PrCheck| row.pr_id == pr_id && row.name == name;
    let canonical = tx.get::<v1::PrCheck>(&id).cloned();
    if canonical.as_ref().is_some_and(|row| !owned(row)) {
        return Err(issue(IssueCode::OwnershipUncertain));
    }
    let legacy_id = legacy_check_id(pr_id, name);
    let legacy = tx
        .get::<v1::PrCheck>(&legacy_id)
        .filter(|row| owned(row))
        .cloned();
    if legacy.is_some() {
        tx.remove::<v1::PrCheck>(&legacy_id);
    }
    let mut check = match (canonical, legacy) {
        (Some(mut check), Some(legacy)) => {
            check.log_ref = check.log_ref.or(legacy.log_ref);
            let base =
                crate::mission::revision(&check.r#ref).max(crate::mission::revision(&legacy.r#ref));
            check.r#ref = Some(tx.make_ref("pr_checks", &id, base));
            check
        }
        (Some(check), None) => check,
        (None, Some(legacy)) => v1::PrCheck {
            r#ref: Some(tx.make_ref("pr_checks", &id, crate::mission::revision(&legacy.r#ref))),
            ..legacy
        },
        (None, None) => v1::PrCheck {
            r#ref: Some(tx.make_ref("pr_checks", &id, 0)),
            pr_id: pr_id.to_owned(),
            name: name.to_owned(),
            ..Default::default()
        },
    };
    let settled = check.status == Some(status as i32)
        && check.head_sha == head_sha
        && check.completed_at.is_some()
        && completed_at.is_some();
    check.status = Some(status as i32);
    check.head_sha = head_sha.to_owned();
    if log_ref.is_some() {
        check.log_ref = log_ref;
    }
    if !settled {
        check.completed_at = completed_at;
    }
    bump(&mut check.r#ref);
    tx.put(check);
    Ok(())
}

/// Provisions configured forge credentials into the host vault; every forge key is checked before any is written.
pub async fn provision_forge_tokens(
    daemon: &AkortDaemon,
    tokens: &BTreeMap<String, crate::state::SecretRef>,
) -> Result<(), String> {
    let unsupported = tokens
        .keys()
        .filter(|forge| forge.as_str() != GITHUB)
        .count();
    if unsupported > 0 {
        return Err(format!(
            "{unsupported} forge token entr{} name an unsupported forge (supported: {GITHUB})",
            if unsupported == 1 { "y" } else { "ies" }
        ));
    }
    for secret_ref in tokens.values() {
        github::provision_token(daemon, secret_ref).await?;
    }
    Ok(())
}

fn apply(tx: &mut Tx, target: &Target, observed: &ForgePr) -> Result<Observed, Rejection> {
    if !still_current(tx, target)? {
        return Ok(Observed::Gone);
    }
    let pr_id = target.pr_id.as_str();
    let polled_head = target.pr.head_sha.as_str();
    let head = observed.head_sha.as_str();
    if !head.is_empty() && polled_head != head {
        cancel_landing(tx, pr_id, polled_head)?;
        retire_guide(tx, pr_id);
        update_pr(tx, pr_id, |pr| {
            pr.head_sha = head.to_owned();
            pr.approved_head_sha = None;
            true
        });
    }
    if observed.state == ForgePrState::Closed {
        cancel_landing(tx, pr_id, if head.is_empty() { polled_head } else { head })?;
    }
    let checks = observed.checks.as_deref().unwrap_or_default();
    let mut statuses = worst_per_name(checks);
    let foreign = |tx: &Tx, name: &str| {
        tx.get::<v1::PrCheck>(&check_id(pr_id, name))
            .is_some_and(|row| row.pr_id != pr_id || row.name != name)
    };
    let collided: Vec<&str> = statuses
        .keys()
        .copied()
        .filter(|name| foreign(tx, name))
        .collect();
    let held = !collided.is_empty();
    if held {
        tracing::warn!(pr = %pr_id, checks = collided.len(), "PR check keys belong to other checks; the PR stays blocked");
        statuses.retain(|name, _| !collided.contains(name));
        for status in statuses.values_mut() {
            if passing(*status) {
                *status = CheckStatus::Pending;
            }
        }
    }
    for (name, status) in &statuses {
        let owned = |row: &v1::PrCheck| row.pr_id == pr_id && row.name == *name;
        let legacy = tx
            .get::<v1::PrCheck>(&legacy_check_id(pr_id, name))
            .is_some_and(owned);
        let unchanged = !legacy
            && tx
                .get::<v1::PrCheck>(&check_id(pr_id, name))
                .is_some_and(|row| {
                    owned(row) && row.status == Some(*status as i32) && row.head_sha == head
                });
        if !unchanged {
            observe_check(tx, pr_id, name, head, *status)?;
        }
    }
    if held {
        hold_owned_checks(tx, pr_id);
    }
    let current_head = if head.is_empty() { polled_head } else { head };
    let complete =
        observed.checks.is_ok() && !held && !statuses.contains_key(github::INCOMPLETE_CHECK);
    // Owned checks off the current head never gate; a complete read is the whole check set at head.
    let dropped: Vec<String> = tx
        .rows::<v1::PrCheck>()
        .iter()
        .filter(|(_, row)| {
            row.pr_id == pr_id
                && (row.head_sha != current_head
                    || (complete && !statuses.contains_key(row.name.as_str())))
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in dropped {
        tx.remove::<v1::PrCheck>(&key);
    }
    if observed.state != ForgePrState::Merged {
        return Ok(Observed::Open);
    }
    let merged = Some(v1::MergeQueueState::Merged as i32);
    let newly = update_pr(tx, pr_id, |pr| {
        let newly = pr.queue_state != merged;
        pr.queue_state = merged;
        newly
    });
    let (repo_id, number) = (&target.pr.repo_id, target.pr.number);
    settle_merge_stage(tx, &format!("land:{repo_id}:{number}:{head}"))?;
    Ok(Observed::Merged { newly })
}

/// Rewrites the PR row through `change`, bumping its revision only when `change` reports a write.
fn update_pr(tx: &mut Tx, pr_id: &str, change: impl FnOnce(&mut v1::PullRequest) -> bool) -> bool {
    let Some(mut pr) = tx.get::<v1::PullRequest>(pr_id).cloned() else {
        return false;
    };
    let changed = change(&mut pr);
    if changed {
        bump(&mut pr.r#ref);
        tx.put(pr);
    }
    changed
}

/// Cancels the PR's unclaimed landing at `head` exactly as `WithdrawMerge` does; a claimed, settled or absent landing is left alone.
fn cancel_landing(tx: &mut Tx, pr_id: &str, head: &str) -> Result<(), Rejection> {
    let Some(pr) = tx.get::<v1::PullRequest>(pr_id).cloned() else {
        return Ok(());
    };
    if head.is_empty() {
        return Ok(());
    }
    let request = v1::WithdrawMergeRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                entity_id: Some(pr_id.to_owned()),
                ..Default::default()
            }),
            expected_revision: crate::mission::revision(&pr.r#ref),
            ..Default::default()
        }),
        head_sha: head.to_owned(),
    };
    match crate::mission::withdraw_merge(tx, &request) {
        Err(rejection)
            if matches!(
                rejection.code(),
                Some(IssueCode::GateBlocked | IssueCode::NotFound)
            ) => {}
        Err(rejection) => return Err(rejection),
        Ok(_) => {}
    }
    surface_claimed_stages(tx, &pr, head);
    Ok(())
}

/// Stages a withdrawal could not cancel belong to a landing already in flight; they need attention, never silent success.
fn surface_claimed_stages(tx: &mut Tx, pr: &v1::PullRequest, head: &str) {
    let prefix = format!("land:{}:{}:{head}:", pr.repo_id, pr.number);
    let live = [
        Some(v1::LandingStageState::Pending as i32),
        Some(v1::LandingStageState::Running as i32),
    ];
    let claimed: Vec<v1::LandingStage> = tx
        .rows::<v1::LandingStage>()
        .range(prefix.clone()..)
        .take_while(|(id, _)| id.starts_with(&prefix))
        .filter(|(_, stage)| stage.lane_id == pr.lane_id && live.contains(&stage.state))
        .map(|(_, stage)| stage.clone())
        .collect();
    for mut stage in claimed {
        stage.state = Some(v1::LandingStageState::Ambiguous as i32);
        bump(&mut stage.r#ref);
        tx.put(stage);
    }
}

/// The PR's guide describes a head the forge no longer has (as `UnlinkPr` drops it); its old-head checks are pruned with every observation.
fn retire_guide(tx: &mut Tx, pr_id: &str) {
    let guide: Vec<String> = tx
        .rows::<v1::GuideEntry>()
        .iter()
        .filter(|(_, entry)| entry.pr_id == pr_id)
        .map(|(key, _)| key.clone())
        .collect();
    for key in guide {
        tx.remove::<v1::GuideEntry>(&key);
    }
}

fn passing(status: CheckStatus) -> bool {
    matches!(status, CheckStatus::Success | CheckStatus::Skipped)
}

/// A colliding check can't be recorded, so every passing check this PR owns, at any head and found by its own row, is held pending.
fn hold_owned_checks(tx: &mut Tx, pr_id: &str) {
    let held: Vec<v1::PrCheck> = tx
        .rows::<v1::PrCheck>()
        .values()
        .filter(|row| {
            row.pr_id == pr_id
                && row
                    .status
                    .and_then(|raw| CheckStatus::try_from(raw).ok())
                    .is_some_and(passing)
        })
        .cloned()
        .collect();
    for mut row in held {
        row.status = Some(CheckStatus::Pending as i32);
        row.completed_at = None;
        bump(&mut row.r#ref);
        tx.put(row);
    }
}

fn severity(status: CheckStatus) -> u8 {
    match status {
        CheckStatus::Success => 0,
        CheckStatus::Skipped => 1,
        CheckStatus::Pending => 2,
        CheckStatus::Running => 3,
        CheckStatus::Cancelled => 4,
        CheckStatus::Failure => 5,
    }
}

/// One status per check name; a duplicate name never lets a success hide a failure.
fn worst_per_name(checks: &[ForgeCheck]) -> BTreeMap<&str, CheckStatus> {
    let mut out: BTreeMap<&str, CheckStatus> = BTreeMap::new();
    for check in checks {
        let slot = out.entry(&check.name).or_insert(check.status);
        if severity(check.status) > severity(*slot) {
            *slot = check.status;
        }
    }
    out
}

/// A forge merge proves only the merge stage; verify and cleanup stay with the landing intent.
fn settle_merge_stage(tx: &mut Tx, landing_key: &str) -> Result<(), Rejection> {
    let prefix = format!("{landing_key}:");
    let merge_stages: Vec<v1::LandingStage> = tx
        .rows::<v1::LandingStage>()
        .range(prefix.clone()..)
        .take_while(|(id, _)| id.starts_with(&prefix))
        .filter(|(_, stage)| stage.kind == Some(v1::LandingStageKind::Merge as i32))
        .map(|(_, stage)| stage.clone())
        .collect();
    for mut stage in merge_stages {
        let retry_prefix = format!("{}#retry", crate::state::ref_id(&stage.r#ref));
        tx.sql
            .execute(
                "UPDATE outbox SET state = 'done'
                 WHERE kind = 'retry_landing' AND state != 'done'
                   AND substr(intent_key, 1, length(?1)) = ?1",
                params![retry_prefix],
            )
            .map_err(|_| issue(IssueCode::Unsupported))?;
        if stage.state != Some(v1::LandingStageState::Succeeded as i32) {
            stage.state = Some(v1::LandingStageState::Succeeded as i32);
            bump(&mut stage.r#ref);
            tx.put(stage);
        }
    }
    Ok(())
}

/// What a failure backs off: one PR (a 404), one repo (transport or 5xx), or the whole token.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    Credential,
    Repo(String),
    Pr(String),
}

fn scope_of(error: &ForgeError, repo: &str, pr_id: &str) -> Scope {
    match error {
        ForgeError::NotFound | ForgeError::Conflict(_) => Scope::Pr(pr_id.to_owned()),
        ForgeError::RateLimited { .. } | ForgeError::Unauthorized => Scope::Credential,
        ForgeError::Transient(_) => Scope::Repo(repo.to_owned()),
    }
}

#[derive(Debug, Clone, Copy)]
struct Backoff {
    failures: u32,
    not_before: DateTime<Utc>,
}

/// One poll and its fence: the PR row and its write cursor it was issued for and, when the slug came from a remote, the repo root it was read from.
#[derive(Debug)]
struct Target {
    pr_id: String,
    pr: v1::PullRequest,
    cursor: Option<i64>,
    project_id: Option<String>,
    root: Option<PathBuf>,
}

/// Polls every watched, unmerged GitHub PR; backs off per repo and never polls a repo before its deadline.
pub struct PrSync {
    client: Arc<dyn ForgeClient>,
    vault: Arc<dyn SecretVault>,
    backoff: Mutex<BTreeMap<Scope, Backoff>>,
}

impl std::fmt::Debug for PrSync {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrSync")
            .field("backoff", &*self.backoff.lock())
            .finish_non_exhaustive()
    }
}

impl PrSync {
    pub fn new(client: Arc<dyn ForgeClient>, vault: Arc<dyn SecretVault>) -> Self {
        Self {
            client,
            vault,
            backoff: Mutex::default(),
        }
    }

    fn deadline(&self, scope: &Scope) -> Option<DateTime<Utc>> {
        self.backoff.lock().get(scope).map(|b| b.not_before)
    }

    /// When `repo_id` may next be polled: the later of its own and its credential's backoff.
    pub fn not_before(&self, forge_key: &str, repo_id: &str) -> Option<DateTime<Utc>> {
        if forge_key != GITHUB {
            return None;
        }
        self.deadline(&Scope::Credential)
            .max(self.deadline(&Scope::Repo(repo_id.to_owned())))
    }

    pub fn pr_not_before(&self, pr_id: &str) -> Option<DateTime<Utc>> {
        self.deadline(&Scope::Pr(pr_id.to_owned()))
    }

    fn succeeded(&self, repo_id: &str, pr_id: &str) {
        let mut map = self.backoff.lock();
        map.remove(&Scope::Credential);
        map.remove(&Scope::Repo(repo_id.to_owned()));
        map.remove(&Scope::Pr(pr_id.to_owned()));
    }

    /// At response time `now`, a rate limit waits for its latest hint; everything else waits an exponential, jittered, capped delay.
    fn failed(&self, scope: Scope, now: DateTime<Utc>, error: &ForgeError) {
        let mut map = self.backoff.lock();
        let entry = map.entry(scope).or_insert(Backoff {
            failures: 0,
            not_before: now,
        });
        let exponent = entry.failures.min(16);
        entry.failures = entry.failures.saturating_add(1);
        let base = (BASE_BACKOFF * 2i32.pow(exponent)).min(MAX_BACKOFF);
        let jitter_ms = rand::rng().random_range(0..=base.num_milliseconds() / 2);
        let delay = base + Duration::milliseconds(jitter_ms);
        entry.not_before = match error {
            ForgeError::RateLimited { after, until } => after
                .map(|after| now + after)
                .max(*until)
                .map_or(now + delay.max(SECONDARY_LIMIT_FLOOR), |at| at.max(now)),
            _ => now + delay,
        };
    }

    pub async fn credential_status(&self) -> ForgeCredentialStatus {
        credential_status_in_vault(self.vault.as_ref(), GITHUB).await
    }

    async fn token(&self) -> Option<ForgeToken> {
        load_token(self.vault.as_ref()).await
    }

    /// Executes queued forge writes and landings through this sync's client and vault.
    pub async fn drain_outbox(&self, daemon: &AkortDaemon) -> Result<ForgeOutboxReport, Status> {
        drain_forge_outbox(daemon, self.client.as_ref(), self.vault.as_ref()).await
    }

    /// One poll round over every due repo at the daemon clock's `now`.
    pub async fn run_once(&self, daemon: &AkortDaemon) -> Result<RunReport, Status> {
        let now = daemon.now();
        let targets: Vec<Target> = daemon
            .host(|tx| {
                let s = tx.state();
                s.tables
                    .prs
                    .values()
                    .filter(|pr| {
                        pr.watched
                            && pr.forge_key == GITHUB
                            && pr.queue_state != Some(v1::MergeQueueState::Merged as i32)
                    })
                    .map(|pr| {
                        let pr_id = crate::state::ref_id(&pr.r#ref);
                        Ok(Target {
                            cursor: write_cursor(tx.sql, &pr_id)?,
                            pr_id,
                            pr: pr.clone(),
                            root: None,
                            project_id: s
                                .internal
                                .nodes
                                .get(&pr.lane_id)
                                .and_then(|meta| s.get::<v1::Mission>(&meta.mission_id))
                                .map(|mission| mission.project_id.clone())
                                .filter(|id| !id.is_empty()),
                        })
                    })
                    .collect()
            })
            .await?
            .map_err(crate::error::issue_status)?;
        let (repos, unresolved) = resolve_slugs(daemon, targets).await?;
        let mut report = RunReport {
            unresolved,
            ..RunReport::default()
        };
        if unresolved > 0 {
            tracing::debug!(
                unresolved,
                "watched PRs without a GitHub remote are not polled"
            );
        }
        let mut due = Vec::new();
        for (repo, targets) in repos {
            if self.not_before(GITHUB, &repo).is_some_and(|at| at > now) {
                report.deferred += targets.len();
            } else {
                due.push((repo, targets));
            }
        }
        if due.is_empty() {
            return Ok(report);
        }
        let Some(token) = self.token().await else {
            tracing::warn!(forge = GITHUB, "no forge credential; PR sync backs off");
            self.failed(Scope::Credential, now, &ForgeError::Unauthorized);
            report.deferred += due.iter().map(|(_, t)| t.len()).sum::<usize>();
            return Ok(report);
        };
        let total: usize = due.iter().map(|(_, t)| t.len()).sum();
        let mut attempted = 0;
        'round: for (repo, targets) in due {
            for target in targets {
                if self.pr_not_before(&target.pr_id).is_some_and(|at| at > now) {
                    continue;
                }
                attempted += 1;
                let answer = self
                    .client
                    .pull_request(&token, &repo, target.pr.number)
                    .await;
                let answered = daemon.now();
                let pr_id = target.pr_id.clone();
                let failure = match &answer {
                    Ok(observed) => observed.checks.as_ref().err().cloned(),
                    Err(error) => Some(error.clone()),
                };
                if let Ok(observed) = answer {
                    self.succeeded(&repo, &pr_id);
                    report.polled += 1;
                    let mut credential_limit = None;
                    let files = match self
                        .client
                        .pull_request_files(&token, &repo, target.pr.number)
                        .await
                    {
                        Ok(files) => files,
                        Err(
                            error @ (ForgeError::RateLimited { .. } | ForgeError::Unauthorized),
                        ) => {
                            credential_limit = Some((daemon.now(), error));
                            None
                        }
                        Err(error) => {
                            tracing::warn!(forge = GITHUB, %repo, pr = %pr_id, %error, "forge file listing failed; keeping the stored changes");
                            None
                        }
                    };
                    let outcome = observe_target(daemon, target, &observed, files).await?;
                    if outcome == (Observed::Merged { newly: true }) {
                        report.merged.push(pr_id.clone());
                    }
                    if let Some((at, error)) = credential_limit {
                        tracing::warn!(forge = GITHUB, %repo, pr = %pr_id, %error, "forge file listing hit a credential limit; backing off");
                        self.failed(Scope::Credential, at, &error);
                        break 'round;
                    }
                } else {
                    report.failed += 1;
                }
                let Some(error) = failure else { continue };
                tracing::warn!(forge = GITHUB, %repo, pr = %pr_id, %error, "forge poll failed; backing off");
                let scope = scope_of(&error, &repo, &pr_id);
                let (credential, shared) =
                    (scope == Scope::Credential, !matches!(scope, Scope::Pr(_)));
                self.failed(scope, answered, &error);
                if credential {
                    break 'round;
                }
                if shared {
                    break;
                }
            }
        }
        report.deferred += total - attempted;
        Ok(report)
    }
}

/// Groups targets by GitHub `owner/name`: a slug `repo_id` passes through, others read their project repo's remotes.
async fn resolve_slugs(
    daemon: &AkortDaemon,
    targets: Vec<Target>,
) -> Result<(BTreeMap<String, Vec<Target>>, usize), Status> {
    let projects: BTreeSet<String> = targets
        .iter()
        .filter(|t| !repo::valid_repo(&t.pr.repo_id))
        .filter_map(|t| t.project_id.clone())
        .collect();
    let roots: BTreeMap<String, PathBuf> = if projects.is_empty() {
        BTreeMap::new()
    } else {
        daemon
            .query_ledger(move |sql| {
                let mut roots = BTreeMap::new();
                for project in projects {
                    if let Some(root) = crate::docs::bound_root(sql, &project)? {
                        roots.insert(project, root);
                    }
                }
                Ok(roots)
            })
            .await?
    };
    tokio::task::spawn_blocking(move || {
        let mut repos: BTreeMap<String, Vec<Target>> = BTreeMap::new();
        let mut unresolved = 0;
        for mut target in targets {
            let slug = if repo::valid_repo(&target.pr.repo_id) {
                Some(target.pr.repo_id.clone())
            } else {
                let root = target
                    .project_id
                    .as_ref()
                    .and_then(|project| roots.get(project));
                target.root = root.cloned();
                root.and_then(|root| repo::remote_slug(root, &target.pr.repo_id))
            };
            match slug {
                Some(slug) => repos.entry(slug).or_default().push(target),
                None => unresolved += 1,
            }
        }
        (repos, unresolved)
    })
    .await
    .map_err(|_| Status::internal("PR repo resolution task failed"))
}

pub const OUTBOX_KIND_LAND_LANE: &str = "land_lane";
pub const OUTBOX_KIND_RETRY_LANDING: &str = "retry_landing";
pub const OUTBOX_KIND_FORGE_REPLY: &str = "forge_reply";
pub const OUTBOX_KIND_FORGE_RESOLVE: &str = "forge_resolve";
pub const OUTBOX_KIND_FORGE_APPROVE: &str = "forge_approve";

const FORGE_OUTBOX_KINDS: [&str; 5] = [
    OUTBOX_KIND_LAND_LANE,
    OUTBOX_KIND_RETRY_LANDING,
    OUTBOX_KIND_FORGE_REPLY,
    OUTBOX_KIND_FORGE_RESOLVE,
    OUTBOX_KIND_FORGE_APPROVE,
];

pub fn is_forge_outbox_kind(kind: &str) -> bool {
    FORGE_OUTBOX_KINDS.contains(&kind)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgeReplyPayload {
    pub pr_id: String,
    pub thread_id: String,
    pub head_sha: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgeResolvePayload {
    pub pr_id: String,
    pub thread_id: String,
    pub resolved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgeApprovePayload {
    pub pr_id: String,
    pub head_sha: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ForgeOutboxReport {
    pub completed: usize,
    pub failed: usize,
    pub retryable: usize,
}

/// Process-wide so it needs no daemon field; `notify_waiters` wakes every daemon's drain loop and never leaves a stray permit.
static FORGE_WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

type DrainLocks = BTreeMap<PathBuf, std::sync::Weak<tokio::sync::Mutex<()>>>;

/// Per-daemon drain locks keyed by state dir, so one outbox row is never sent twice while other daemons drain freely.
static DRAINS: Mutex<DrainLocks> = Mutex::new(BTreeMap::new());

/// Live [`spawn`] pollers per daemon state dir.
static POLLERS: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());

fn drain_lock(daemon: &AkortDaemon) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = DRAINS.lock();
    locks.retain(|_, lock| lock.strong_count() > 0);
    let key = daemon.state_dir().to_path_buf();
    if let Some(lock) = locks.get(&key).and_then(std::sync::Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

struct PollerGuard(PathBuf);

impl PollerGuard {
    fn new(daemon: &AkortDaemon) -> Self {
        let key = daemon.state_dir().to_path_buf();
        *POLLERS.lock().entry(key.clone()).or_default() += 1;
        Self(key)
    }
}

impl Drop for PollerGuard {
    fn drop(&mut self) {
        let mut pollers = POLLERS.lock();
        if let Some(count) = pollers.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                pollers.remove(&self.0);
            }
        }
    }
}

/// Whether a [`spawn`] poller is running for `daemon`, so other workers wake it instead of draining themselves.
pub fn has_active_poller(daemon: &AkortDaemon) -> bool {
    POLLERS.lock().contains_key(daemon.state_dir())
}

/// Wakes forge outbox drains now; call after committing a forge or landing intent.
pub fn wake_forge_outbox() {
    FORGE_WAKE.notify_waiters();
}

/// The GitHub token stored in `vault`; read failures and malformed records log without detail.
async fn load_token(vault: &dyn SecretVault) -> Option<ForgeToken> {
    match vault.get(&token_key(GITHUB)).await {
        Ok(Some(bytes)) => {
            let token = parse_vault_record(&bytes).map(|(token, _)| token);
            if token.is_none() {
                tracing::warn!(
                    forge = GITHUB,
                    "stored forge credential is malformed; ignoring it"
                );
            }
            token
        }
        Ok(None) => None,
        Err(_) => {
            tracing::warn!(
                forge = GITHUB,
                "forge credential unavailable: vault read failed"
            );
            None
        }
    }
}

#[derive(Debug)]
struct OutboxRow {
    intent_key: String,
    kind: String,
    target_id: String,
    payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Completed,
    Failed,
    Retryable,
    Skipped,
}

impl ForgeOutboxReport {
    fn count(&mut self, step: Step) {
        match step {
            Step::Completed => self.completed += 1,
            Step::Failed => self.failed += 1,
            Step::Retryable => self.retryable += 1,
            Step::Skipped => {}
        }
    }
}

enum Prep<T> {
    Done(Step),
    Run(T),
}

fn open_forge_rows(sql: &rusqlite::Connection) -> Result<Vec<OutboxRow>, rusqlite::Error> {
    let mut stmt = sql.prepare(
        "SELECT intent_key, kind, target_id, payload FROM outbox
         WHERE kind IN (?1, ?2, ?3, ?4, ?5) AND state IN ('pending', 'claimed')
         ORDER BY rowid ASC",
    )?;
    stmt.query_map(rusqlite::params_from_iter(FORGE_OUTBOX_KINDS), |row| {
        Ok(OutboxRow {
            intent_key: row.get(0)?,
            kind: row.get(1)?,
            target_id: row.get(2)?,
            payload: row.get(3)?,
        })
    })?
    .collect()
}

/// Claims a live row; the returned generation fences the settle that follows the forge call.
fn claim(tx: &Tx, intent_key: &str) -> Result<Option<i64>, Rejection> {
    let claimed = tx
        .sql
        .execute(
            "UPDATE outbox SET state = 'claimed', claim_generation = claim_generation + 1
             WHERE intent_key = ?1 AND state != 'done'",
            params![intent_key],
        )
        .map_err(sql_error)?;
    if claimed == 0 {
        return Ok(None);
    }
    tx.sql
        .query_row(
            "SELECT claim_generation FROM outbox WHERE intent_key = ?1",
            params![intent_key],
            |row| row.get(0),
        )
        .map(Some)
        .map_err(sql_error)
}

fn holds_claim(tx: &Tx, intent_key: &str, generation: i64) -> Result<bool, Rejection> {
    tx.sql
        .query_row(
            "SELECT 1 FROM outbox WHERE intent_key = ?1 AND state = 'claimed' AND claim_generation = ?2",
            params![intent_key, generation],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
        .map_err(sql_error)
}

/// Moves our claimed row to `done` (terminal) or back to `pending` (retry later).
fn release(tx: &Tx, intent_key: &str, generation: i64, done: bool) -> Result<(), Rejection> {
    tx.sql
        .execute(
            "UPDATE outbox SET state = ?3 WHERE intent_key = ?1 AND state = 'claimed' AND claim_generation = ?2",
            params![intent_key, generation, if done { "done" } else { "pending" }],
        )
        .map(|_| ())
        .map_err(sql_error)
}

/// Where a PR's slug must be read from: `None` when `repo_id` is already a slug or its project has no bound root.
fn pr_root(tx: &Tx, pr: &v1::PullRequest) -> Result<Option<PathBuf>, Rejection> {
    if repo::valid_repo(&pr.repo_id) {
        return Ok(None);
    }
    let project = tx
        .internal_ref()
        .nodes
        .get(&pr.lane_id)
        .and_then(|meta| tx.get::<v1::Mission>(&meta.mission_id))
        .map(|mission| mission.project_id.clone())
        .filter(|id| !id.is_empty());
    match project {
        Some(project) => crate::docs::bound_root(tx.sql, &project).map_err(sql_error),
        None => Ok(None),
    }
}

async fn resolve_slug(repo_id: &str, root: Option<PathBuf>) -> Option<String> {
    if repo::valid_repo(repo_id) {
        return Some(repo_id.to_owned());
    }
    let root = root?;
    let repo_id = repo_id.to_owned();
    tokio::task::spawn_blocking(move || repo::remote_slug(&root, &repo_id))
        .await
        .ok()
        .flatten()
}

fn no_remote() -> ForgeError {
    ForgeError::Conflict("repository has no GitHub remote".into())
}

/// A retry is worth it only for failures that can clear on their own.
fn retryable(error: &ForgeError) -> bool {
    matches!(
        error,
        ForgeError::Transient(_) | ForgeError::RateLimited { .. } | ForgeError::Unauthorized
    )
}

#[derive(Debug, Clone)]
struct Landing {
    key: String,
    lane_id: String,
    head: String,
}

impl Landing {
    fn stage(&self, ordinal: usize) -> String {
        format!("{}:{ordinal}", self.key)
    }
}

/// The landing a row drives: a `land_lane` row is keyed by its landing, a `retry_landing` row by `{stage_id}#retry{rev}`.
fn landing_of(tx: &Tx, row: &OutboxRow) -> Option<Landing> {
    if row.kind == OUTBOX_KIND_LAND_LANE {
        let payload = String::from_utf8(row.payload.clone())
            .ok()
            .filter(|h| !h.is_empty());
        let head = payload.or_else(|| {
            tx.get::<v1::LandingStage>(&format!("{}:0", row.intent_key))
                .map(|stage| stage.head_sha.clone())
        })?;
        return Some(Landing {
            key: row.intent_key.clone(),
            lane_id: row.target_id.clone(),
            head,
        });
    }
    let stage_id = row.intent_key.split("#retry").next()?;
    let stage = tx.get::<v1::LandingStage>(stage_id)?;
    let (key, ordinal) = stage_id.rsplit_once(':')?;
    if !matches!(ordinal, "0" | "1" | "2") {
        return None;
    }
    Some(Landing {
        key: key.to_owned(),
        lane_id: stage.lane_id.clone(),
        head: stage.head_sha.clone(),
    })
}

fn stage_state(tx: &Tx, id: &str) -> Option<v1::LandingStageState> {
    tx.get::<v1::LandingStage>(id)
        .and_then(|stage| stage.state)
        .and_then(|raw| v1::LandingStageState::try_from(raw).ok())
}

fn set_stage(tx: &mut Tx, id: &str, state: v1::LandingStageState) {
    let Some(mut stage) = tx.get::<v1::LandingStage>(id).cloned() else {
        return;
    };
    if stage.state != Some(state as i32) {
        stage.state = Some(state as i32);
        bump(&mut stage.r#ref);
        tx.put(stage);
    }
}

fn set_queue(tx: &mut Tx, pr_id: &str, state: v1::MergeQueueState) {
    update_pr(tx, pr_id, |pr| {
        let changed = pr.queue_state != Some(state as i32);
        pr.queue_state = Some(state as i32);
        changed
    });
}

/// A failed landing leaves a withdrawn or merged PR as it is.
fn fail_queue(tx: &mut Tx, pr_id: &str) {
    update_pr(tx, pr_id, |pr| {
        let keep = [
            Some(v1::MergeQueueState::Withdrawn as i32),
            Some(v1::MergeQueueState::Merged as i32),
            Some(v1::MergeQueueState::Failed as i32),
        ];
        if keep.contains(&pr.queue_state) {
            return false;
        }
        pr.queue_state = Some(v1::MergeQueueState::Failed as i32);
        true
    });
}

/// Completes the landed node, releases its locks with planned-lock handoff, succeeds cleanup and retires every intent of this landing.
fn cleanup_landing(tx: &mut Tx, landing: &Landing) -> Result<(), Rejection> {
    let locks: Vec<(String, String, String)> = tx
        .rows::<v1::FileLock>()
        .iter()
        .filter(|(_, lock)| lock.holder_lane_id == landing.lane_id)
        .map(|(key, lock)| {
            (
                key.clone(),
                lock.holder_lane_id.clone(),
                lock.canonical_path.clone(),
            )
        })
        .collect();
    if let Some(mut node) = tx.get::<v1::PlanNode>(&landing.lane_id).cloned() {
        {
            let mut meta = tx
                .internal()
                .nodes
                .entry(landing.lane_id.clone())
                .or_default();
            meta.done = true;
            meta.running = false;
        }
        node.revision += 1;
        tx.put(node);
        hooks::on_done(tx, &landing.lane_id, Some(&landing.head))?;
    }
    if locks.is_empty() {
        if let Some(mission_id) = tx
            .internal_ref()
            .nodes
            .get(&landing.lane_id)
            .map(|m| m.mission_id.clone())
            .filter(|m| !m.is_empty())
        {
            crate::plan_engine::grants::handoff_planned_locks(tx, &mission_id);
        }
    } else {
        crate::plan_engine::grants::release_locks_and_handoff(tx, &locks)?;
    }
    set_stage(tx, &landing.stage(2), v1::LandingStageState::Succeeded);
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'done'
             WHERE kind IN (?2, ?3) AND state != 'done'
               AND (intent_key = ?1 OR substr(intent_key, 1, length(?1) + 1) = ?1 || ':')",
            params![
                landing.key,
                OUTBOX_KIND_LAND_LANE,
                OUTBOX_KIND_RETRY_LANDING
            ],
        )
        .map_err(sql_error)?;
    Ok(())
}

fn landing_blockers(tx: &Tx, landing: &Landing) -> Result<Vec<v1::Blocker>, Rejection> {
    lane_blockers(
        tx.state(),
        tx.sql,
        tx.env,
        &landing.lane_id,
        Some(&landing.head),
    )
    .map_err(|_| issue(IssueCode::Unsupported))
}

/// The PR a landing acts on; with obligations it is the one named by the landing key, never another PR at the same head.
fn landing_pr(tx: &Tx, landing: &Landing) -> Option<v1::PullRequest> {
    let pr = if gate::has_obligations(tx.state(), &landing.lane_id) {
        tx.rows::<v1::PullRequest>().values().find(|pr| {
            pr.lane_id == landing.lane_id
                && landing.key == format!("land:{}:{}:{}", pr.repo_id, pr.number, landing.head)
        })
    } else {
        lane_pr(tx.state(), &landing.lane_id)
    };
    pr.filter(|pr| {
        pr.head_sha == landing.head && pr.queue_state != Some(v1::MergeQueueState::Withdrawn as i32)
    })
    .cloned()
}

/// Whether a lane with obligations now lands through another PR than `pr_id`.
fn superseded(tx: &Tx, landing: &Landing, pr_id: &str) -> bool {
    gate::has_obligations(tx.state(), &landing.lane_id)
        && lane_pr(tx.state(), &landing.lane_id).is_none_or(|pr| ref_id(&pr.r#ref) != pr_id)
}

fn fail_open_stages(tx: &mut Tx, landing: &Landing) {
    for id in (0..3).map(|i| landing.stage(i)) {
        if stage_state(tx, &id) != Some(v1::LandingStageState::Succeeded) {
            set_stage(tx, &id, v1::LandingStageState::Failed);
        }
    }
}

/// Finishes a merged landing. A lane with obligations must still land through this PR and pass its full gate, else it stays open.
fn finish_landing(tx: &mut Tx, landing: &Landing, pr_id: &str) -> Result<Step, Rejection> {
    if gate::has_obligations(tx.state(), &landing.lane_id) {
        let blockers = landing_blockers(tx, landing)?;
        let superseded = superseded(tx, landing, pr_id);
        if superseded || !blockers.is_empty() {
            tracing::warn!(
                lane = %landing.lane_id, landing = %landing.key, superseded, blockers = blockers.len(),
                "PR merged but the lane cannot finish on it; the node stays open"
            );
            set_stage(tx, &landing.stage(2), v1::LandingStageState::Failed);
            return Ok(Step::Failed);
        }
    }
    cleanup_landing(tx, landing)?;
    Ok(Step::Completed)
}

#[derive(Debug)]
struct MergeJob {
    intent_key: String,
    generation: i64,
    landing: Landing,
    pr_id: String,
    repo_id: String,
    number: u64,
    root: Option<PathBuf>,
    /// The forge already queued this merge, so the drain only checks whether it landed.
    queued: bool,
}

/// Whether an unresolved review thread, failing check or other lane blocker at the landing head forbids merging.
fn landing_blocked(tx: &Tx, landing: &Landing, pr: &v1::PullRequest) -> Result<bool, Rejection> {
    Ok(pr.unresolved_count > 0 || !landing_blockers(tx, landing)?.is_empty())
}

/// Claims a landing row and advances it as far as it can go without the forge: verify, idempotent merge, cleanup.
fn prepare_landing(tx: &mut Tx, row: &OutboxRow) -> Result<Prep<MergeJob>, Rejection> {
    use v1::LandingStageState as S;
    let Some(generation) = claim(tx, &row.intent_key)? else {
        return Ok(Prep::Done(Step::Skipped));
    };
    let finish = |tx: &mut Tx| release(tx, &row.intent_key, generation, true);
    let Some(landing) = landing_of(tx, row) else {
        finish(tx)?;
        return Ok(Prep::Done(Step::Failed));
    };
    let ids: Vec<String> = (0..3).map(|i| landing.stage(i)).collect();
    if ids
        .iter()
        .any(|id| tx.get::<v1::LandingStage>(id).is_none())
    {
        finish(tx)?;
        return Ok(Prep::Done(Step::Failed));
    }
    let Some(pr) = landing_pr(tx, &landing) else {
        fail_open_stages(tx, &landing);
        finish(tx)?;
        return Ok(Prep::Done(Step::Failed));
    };
    let pr_id = ref_id(&pr.r#ref);
    let merged = pr.queue_state == Some(v1::MergeQueueState::Merged as i32);
    if superseded(tx, &landing, &pr_id) {
        tracing::warn!(lane = %landing.lane_id, landing = %landing.key, merged, "the lane now lands through another PR; this landing never finishes it");
        if merged {
            set_stage(tx, &ids[1], S::Succeeded);
        }
        fail_open_stages(tx, &landing);
        fail_queue(tx, &pr_id);
        finish(tx)?;
        return Ok(Prep::Done(Step::Failed));
    }
    let states: Vec<Option<S>> = ids.iter().map(|id| stage_state(tx, id)).collect();
    if states
        .iter()
        .any(|s| matches!(s, Some(S::Failed | S::Ambiguous)))
    {
        finish(tx)?;
        return Ok(Prep::Done(Step::Failed));
    }
    if states[0] != Some(S::Succeeded) {
        if !merged && landing_blocked(tx, &landing, &pr)? {
            set_stage(tx, &ids[0], S::Failed);
            fail_queue(tx, &pr_id);
            finish(tx)?;
            return Ok(Prep::Done(Step::Failed));
        }
        set_stage(tx, &ids[0], S::Succeeded);
    }
    if states[1] != Some(S::Succeeded) {
        if merged {
            set_stage(tx, &ids[1], S::Succeeded);
        } else {
            let queued = states[1] == Some(S::Running)
                && pr.queue_state == Some(v1::MergeQueueState::Queued as i32);
            if !queued && states[0] == Some(S::Succeeded) && landing_blocked(tx, &landing, &pr)? {
                set_stage(tx, &ids[1], S::Failed);
                fail_queue(tx, &pr_id);
                finish(tx)?;
                return Ok(Prep::Done(Step::Failed));
            }
            if !queued {
                set_stage(tx, &ids[1], S::Running);
                set_queue(tx, &pr_id, v1::MergeQueueState::Merging);
            }
            return Ok(Prep::Run(MergeJob {
                intent_key: row.intent_key.clone(),
                generation,
                root: pr_root(tx, &pr)?,
                landing,
                pr_id,
                repo_id: pr.repo_id,
                number: pr.number,
                queued,
            }));
        }
    }
    let step = finish_landing(tx, &landing, &pr_id)?;
    finish(tx)?;
    Ok(Prep::Done(step))
}

async fn run_merge(
    client: &dyn ForgeClient,
    token: &ForgeToken,
    job: &MergeJob,
) -> Result<ForgeMergeOutcome, ForgeError> {
    let slug = resolve_slug(&job.repo_id, job.root.clone())
        .await
        .ok_or_else(no_remote)?;
    if !job.queued {
        return client
            .merge_pr(token, &slug, job.number, &job.landing.head)
            .await;
    }
    let observed = client.pull_request(token, &slug, job.number).await?;
    match observed.state {
        ForgePrState::Merged if observed.head_sha == job.landing.head => {
            Ok(ForgeMergeOutcome::Merged)
        }
        ForgePrState::Open if observed.head_sha == job.landing.head => {
            Ok(ForgeMergeOutcome::Queued)
        }
        ForgePrState::Open => Err(ForgeError::Conflict("head sha changed while queued".into())),
        _ => Err(ForgeError::Conflict("queued merge did not land".into())),
    }
}

fn settle_merge(
    tx: &mut Tx,
    job: &MergeJob,
    outcome: Result<ForgeMergeOutcome, ForgeError>,
) -> Result<Step, Rejection> {
    use v1::LandingStageState as S;
    if !holds_claim(tx, &job.intent_key, job.generation)? {
        return Ok(Step::Skipped);
    }
    let at_head = tx
        .get::<v1::PullRequest>(&job.pr_id)
        .is_some_and(|pr| pr.head_sha == job.landing.head);
    match outcome {
        Ok(ForgeMergeOutcome::Merged) => {
            set_stage(tx, &job.landing.stage(1), S::Succeeded);
            if at_head {
                set_queue(tx, &job.pr_id, v1::MergeQueueState::Merged);
            }
            let step = finish_landing(tx, &job.landing, &job.pr_id)?;
            release(tx, &job.intent_key, job.generation, true)?;
            Ok(step)
        }
        Ok(ForgeMergeOutcome::Queued) => {
            if at_head {
                set_queue(tx, &job.pr_id, v1::MergeQueueState::Queued);
            }
            release(tx, &job.intent_key, job.generation, false)?;
            Ok(Step::Retryable)
        }
        Err(error) if retryable(&error) => {
            release(tx, &job.intent_key, job.generation, false)?;
            Ok(Step::Retryable)
        }
        Err(_) => {
            set_stage(tx, &job.landing.stage(1), S::Failed);
            if at_head {
                fail_queue(tx, &job.pr_id);
            }
            release(tx, &job.intent_key, job.generation, true)?;
            Ok(Step::Failed)
        }
    }
}

#[derive(Debug)]
enum ForgeWrite {
    Reply(ForgeReplyPayload),
    Resolve(ForgeResolvePayload),
    Approve(ForgeApprovePayload),
}

impl ForgeWrite {
    fn parse(kind: &str, payload: &[u8]) -> Option<Self> {
        match kind {
            OUTBOX_KIND_FORGE_REPLY => serde_json::from_slice(payload).ok().map(Self::Reply),
            OUTBOX_KIND_FORGE_RESOLVE => serde_json::from_slice(payload).ok().map(Self::Resolve),
            OUTBOX_KIND_FORGE_APPROVE => serde_json::from_slice(payload).ok().map(Self::Approve),
            _ => None,
        }
    }

    fn pr_id(&self) -> &str {
        match self {
            Self::Reply(p) => &p.pr_id,
            Self::Resolve(p) => &p.pr_id,
            Self::Approve(p) => &p.pr_id,
        }
    }

    /// The head a write is bound to; a moved head makes it stale.
    fn head(&self) -> Option<&str> {
        match self {
            Self::Reply(p) => Some(&p.head_sha),
            Self::Approve(p) => Some(&p.head_sha),
            Self::Resolve(_) => None,
        }
    }
}

#[derive(Debug)]
struct WriteJob {
    intent_key: String,
    generation: i64,
    write: ForgeWrite,
    repo_id: String,
    number: u64,
    root: Option<PathBuf>,
}

fn prepare_write(tx: &mut Tx, row: &OutboxRow) -> Result<Prep<WriteJob>, Rejection> {
    let Some(generation) = claim(tx, &row.intent_key)? else {
        return Ok(Prep::Done(Step::Skipped));
    };
    let pr = ForgeWrite::parse(&row.kind, &row.payload).and_then(|write| {
        let pr = tx.get::<v1::PullRequest>(write.pr_id())?.clone();
        let current = write.head().is_none_or(|head| head == pr.head_sha);
        let approved = match &write {
            ForgeWrite::Approve(p) => pr.approved_head_sha.as_deref() == Some(p.head_sha.as_str()),
            _ => true,
        };
        (current && approved).then_some((write, pr))
    });
    let Some((write, pr)) = pr else {
        release(tx, &row.intent_key, generation, true)?;
        return Ok(Prep::Done(Step::Failed));
    };
    Ok(Prep::Run(WriteJob {
        intent_key: row.intent_key.clone(),
        generation,
        root: pr_root(tx, &pr)?,
        write,
        repo_id: pr.repo_id,
        number: pr.number,
    }))
}

async fn run_write(
    client: &dyn ForgeClient,
    token: &ForgeToken,
    job: &WriteJob,
) -> Result<(), ForgeError> {
    let slug = resolve_slug(&job.repo_id, job.root.clone())
        .await
        .ok_or_else(no_remote)?;
    match &job.write {
        ForgeWrite::Reply(p) => {
            client
                .reply_to_review_thread(token, &slug, job.number, &p.thread_id, &p.body)
                .await
        }
        ForgeWrite::Resolve(p) => {
            client
                .resolve_review_thread(token, &slug, job.number, &p.thread_id, p.resolved)
                .await
        }
        ForgeWrite::Approve(p) => {
            client
                .approve_pr(token, &slug, job.number, &p.head_sha)
                .await
        }
    }
}

fn settle_write(
    tx: &mut Tx,
    job: &WriteJob,
    outcome: Result<(), ForgeError>,
) -> Result<Step, Rejection> {
    if !holds_claim(tx, &job.intent_key, job.generation)? {
        return Ok(Step::Skipped);
    }
    let (done, step) = match outcome {
        Ok(()) => (true, Step::Completed),
        Err(error) if retryable(&error) => (false, Step::Retryable),
        Err(_) => (true, Step::Failed),
    };
    release(tx, &job.intent_key, job.generation, done)?;
    Ok(step)
}

async fn drive_row(
    daemon: &AkortDaemon,
    client: &dyn ForgeClient,
    token: &ForgeToken,
    row: OutboxRow,
) -> Result<Step, Status> {
    let row = Arc::new(row);
    let landing = matches!(
        row.kind.as_str(),
        OUTBOX_KIND_LAND_LANE | OUTBOX_KIND_RETRY_LANDING
    );
    if landing {
        let prep_row = row.clone();
        let prep = daemon
            .host(move |tx| prepare_landing(tx, &prep_row))
            .await?
            .map_err(crate::error::issue_status)?;
        let job = match prep {
            Prep::Done(step) => return Ok(step),
            Prep::Run(job) => job,
        };
        let outcome = run_merge(client, token, &job).await;
        if let Err(error) = &outcome {
            tracing::warn!(forge = GITHUB, landing = %job.landing.key, %error, "forge merge did not complete");
        }
        return daemon
            .host(move |tx| settle_merge(tx, &job, outcome))
            .await?
            .map_err(crate::error::issue_status);
    }
    let prep_row = row.clone();
    let prep = daemon
        .host(move |tx| prepare_write(tx, &prep_row))
        .await?
        .map_err(crate::error::issue_status)?;
    let job = match prep {
        Prep::Done(step) => return Ok(step),
        Prep::Run(job) => job,
    };
    let outcome = run_write(client, token, &job).await;
    if let Err(error) = &outcome {
        tracing::warn!(forge = GITHUB, intent = %job.intent_key, %error, "forge write did not complete");
    }
    daemon
        .host(move |tx| settle_write(tx, &job, outcome))
        .await?
        .map_err(crate::error::issue_status)
}

/// Executes every open landing and forge-write intent in outbox order; each row is fenced by its claim generation so a restart or retry never double-applies.
pub async fn drain_forge_outbox(
    daemon: &AkortDaemon,
    client: &dyn ForgeClient,
    vault: &dyn SecretVault,
) -> Result<ForgeOutboxReport, Status> {
    let lock = drain_lock(daemon);
    let _serial = lock.lock().await;
    let rows = daemon
        .query_ledger(|sql| open_forge_rows(sql).map_err(Into::into))
        .await?;
    let mut report = ForgeOutboxReport::default();
    if rows.is_empty() {
        return Ok(report);
    }
    let Some(token) = load_token(vault).await else {
        report.retryable = rows.len();
        return Ok(report);
    };
    for row in rows {
        report.count(drive_row(daemon, client, &token, row).await?);
    }
    Ok(report)
}

/// Drains through GitHub with the daemon's vault; without a vault or a provisioned token it makes no call.
pub async fn drain_default_github_outbox(
    daemon: &AkortDaemon,
) -> Result<ForgeOutboxReport, Status> {
    static CLIENT: std::sync::OnceLock<github::GithubClient> = std::sync::OnceLock::new();
    let Some(vault) = host_vault(daemon) else {
        return Ok(ForgeOutboxReport::default());
    };
    if load_token(vault.as_ref()).await.is_none() {
        return Ok(ForgeOutboxReport::default());
    }
    let client = CLIENT.get_or_init(github::GithubClient::new);
    drain_forge_outbox(daemon, client, vault.as_ref()).await
}

/// The daemon's credential vault, when the host configured one.
pub fn host_vault(daemon: &AkortDaemon) -> Option<Arc<dyn SecretVault>> {
    daemon.mesh().credentials()?.vault().ok().cloned()
}

/// GitHub sync over the daemon's credential vault; without a vault the task ends at once.
pub fn spawn_github(
    daemon: Arc<AkortDaemon>,
    interval: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    match host_vault(&daemon) {
        Some(vault) => {
            let sync = PrSync::new(Arc::new(github::GithubClient::new()), vault);
            spawn(daemon, Arc::new(sync), interval)
        }
        None => {
            tracing::info!("no credential vault; PR forge sync disabled");
            tokio::spawn(async {})
        }
    }
}

/// Polls with [`PrSync::run_once`] then drains the forge outbox every `interval` (floored to [`MIN_POLL_INTERVAL`]), and drains alone on [`wake_forge_outbox`], until daemon shutdown.
pub fn spawn(
    daemon: Arc<AkortDaemon>,
    sync: Arc<PrSync>,
    interval: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    let interval = interval.max(MIN_POLL_INTERVAL);
    let mut shutdown = daemon.shutdown_tx.subscribe();
    let poller = PollerGuard::new(&daemon);
    tokio::spawn(async move {
        let _poller = poller;
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut woken = Box::pin(FORGE_WAKE.notified());
        woken.as_mut().enable();
        loop {
            let poll = tokio::select! {
                _ = shutdown.wait_for(|stopped| *stopped) => return,
                _ = ticker.tick() => true,
                _ = woken.as_mut() => false,
            };
            // Re-arm before working so a wake committed mid-round is never lost.
            woken = Box::pin(FORGE_WAKE.notified());
            woken.as_mut().enable();
            if poll && let Err(status) = sync.run_once(&daemon).await {
                tracing::warn!(%status, "PR forge sync round failed; retrying next tick");
            }
            if let Err(status) = sync.drain_outbox(&daemon).await {
                tracing::warn!(%status, "forge outbox drain failed; retrying next tick");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DaemonConfig;
    use crate::error::DaemonError;
    use crate::mesh::credentials::{CredentialConfig, LeaseStore};
    use crate::mesh::vault::MemoryVault;
    use crate::state::SecretRef;

    const TOKEN: &str = "ghp_UNITprovisioned0123456789";

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let base = std::fs::canonicalize(std::env::temp_dir()).unwrap();
            let dir = base.join(format!("akort-pr-sync-{label}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn token_file(&self, contents: &str) -> String {
            let path = self.0.join("token");
            std::fs::write(&path, contents).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            path.to_str().unwrap().to_owned()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A vault whose every write fails, so a provisioning put never lands.
    struct PutFails(MemoryVault);

    impl SecretVault for PutFails {
        fn put<'a>(&'a self, _: &'a str, _: &'a [u8]) -> crate::Io<'a, Result<(), DaemonError>> {
            Box::pin(async { Err(DaemonError::Invalid("write refused".into())) })
        }
        fn get<'a>(
            &'a self,
            key: &'a str,
        ) -> crate::Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
            self.0.get(key)
        }
        fn delete<'a>(&'a self, key: &'a str) -> crate::Io<'a, Result<(), DaemonError>> {
            self.0.delete(key)
        }
    }

    /// A vault whose every read fails with a distinctive backend error.
    struct GetFails(MemoryVault);

    const BACKEND_DETAIL: &str = "secret-keychain-backend-detail";

    impl SecretVault for GetFails {
        fn put<'a>(
            &'a self,
            key: &'a str,
            secret: &'a [u8],
        ) -> crate::Io<'a, Result<(), DaemonError>> {
            self.0.put(key, secret)
        }
        fn get<'a>(
            &'a self,
            _: &'a str,
        ) -> crate::Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
            Box::pin(async { Err(DaemonError::Invalid(BACKEND_DETAIL.into())) })
        }
        fn delete<'a>(&'a self, key: &'a str) -> crate::Io<'a, Result<(), DaemonError>> {
            self.0.delete(key)
        }
    }

    struct NoForge;

    impl ForgeClient for NoForge {
        fn pull_request<'a>(
            &'a self,
            _: &'a ForgeToken,
            _: &'a str,
            _: u64,
        ) -> crate::Io<'a, Result<ForgePr, ForgeError>> {
            Box::pin(async { Err(ForgeError::Unauthorized) })
        }
    }

    #[derive(Clone, Default)]
    struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn github(secret: SecretRef) -> BTreeMap<String, SecretRef> {
        BTreeMap::from([(GITHUB.to_owned(), secret)])
    }

    #[test]
    fn check_ids_are_length_prefixed_and_disjoint_from_legacy() {
        assert_eq!(check_id("pr-a", "b-ci"), "check:v2:4:pr-a:b-ci");
        assert_ne!(check_id("pr-a", "b-ci"), check_id("pr-a-b", "ci"));
        assert_ne!(check_id("a:b", "c"), check_id("a", "b:c"));
        assert_eq!(
            legacy_check_id("pr-a", "b-ci"),
            legacy_check_id("pr-a-b", "ci")
        );
    }

    #[test]
    fn env_names_and_tokens_are_validated_without_echo() {
        for good in ["GITHUB_TOKEN", "_x", "a1"] {
            assert!(is_valid_env_name(good), "{good}");
        }
        for bad in ["", "1A", "ghp=pasted", "A-B", "É"] {
            assert!(!is_valid_env_name(bad), "{bad}");
        }
        assert_eq!(validate_token(TOKEN), Ok(()));
        for bad in [
            "",
            "ghp secret",
            "ghp\tsecret",
            "ghp\x07",
            "ghp_é",
            "ghp\nx",
        ] {
            let reason = validate_token(bad).expect_err(bad);
            assert!(!reason.contains("ghp"), "{reason}");
        }
    }

    fn parsed(bytes: &[u8]) -> Option<(String, ForgeCredentialSource)> {
        parse_vault_record(bytes).map(|(token, source)| (token.expose().to_owned(), source))
    }

    #[test]
    fn vault_records_parse_strictly_and_bare_tokens_fall_back() {
        let env = vault_record("env:GH_TOKEN", "ghp_ok");
        assert_eq!(
            parsed(env.as_bytes()),
            Some((
                "ghp_ok".into(),
                ForgeCredentialSource::Env("GH_TOKEN".into())
            ))
        );
        let file = vault_record("file:/run/t", "ghp_ok");
        assert_eq!(
            parsed(file.as_bytes()),
            Some((
                "ghp_ok".into(),
                ForgeCredentialSource::File("/run/t".into())
            ))
        );
        assert_eq!(
            parsed(b"ghp_ok\r\n"),
            Some(("ghp_ok".into(), ForgeCredentialSource::Vault))
        );
        for malformed in [
            &b"akort-forge-v1\nenv:GH_TOKEN"[..],
            b"akort-forge-v1\nenv:GH_TOKEN\nghp_ok\nextra",
            b"akort-forge-v1\nenv:GH_TOKEN\nghp_ok\n",
            b"akort-forge-v1\nfile:rel\nghp_ok",
            b"akort-forge-v1\nenv:1x\nghp_ok",
            b"akort-forge-v1\njunk\nghp_ok",
            b"akort-forge-v1\nenv:GH_TOKEN\nhas space",
            b"akort-forge-v1\nenv:GH_TOKEN\n",
            b"",
            b"\n",
            b"a b",
            b"\xff",
        ] {
            assert_eq!(parsed(malformed), None, "{malformed:?}");
        }
    }

    #[tokio::test]
    async fn without_a_vault_nothing_provisions_and_status_says_so() {
        let scratch = Scratch::new("no-vault");
        let daemon = AkortDaemon::open(DaemonConfig::new(scratch.0.join("state"))).unwrap();
        daemon
            .mesh()
            .replace_credentials(Arc::new(LeaseStore::new(None)));
        let path = scratch.token_file(TOKEN);

        let error = provision_forge_tokens(&daemon, &github(SecretRef::File(path)))
            .await
            .expect_err("no vault");
        assert!(error.contains("vault is unavailable"), "{error}");
        assert!(!error.contains(TOKEN));
        assert_eq!(
            github::credential_status(&daemon).await,
            ForgeCredentialStatus::VaultUnavailable
        );
        assert_eq!(
            forge_credential_status(&daemon, GITHUB).await,
            ForgeCredentialStatus::VaultUnavailable
        );
    }

    #[tokio::test]
    async fn a_failed_put_leaves_the_prior_record_untouched() {
        for prior in [Some("ghp_PRIORtoken"), None] {
            let scratch = Scratch::new("put-fails");
            let vault = Arc::new(PutFails(MemoryVault::new()));
            if let Some(prior) = prior {
                vault
                    .0
                    .put(&token_key(GITHUB), prior.as_bytes())
                    .await
                    .unwrap();
            }
            let daemon = AkortDaemon::open(
                DaemonConfig::new(scratch.0.join("state")).with_credentials(CredentialConfig {
                    vault: Some(vault.clone()),
                    ..Default::default()
                }),
            )
            .unwrap();
            let path = scratch.token_file(TOKEN);

            let error = github::provision_token(&daemon, &SecretRef::File(path))
                .await
                .expect_err("put fails");
            assert!(!error.contains(TOKEN), "{error}");
            assert!(!error.contains("write refused"), "{error}");
            let stored = vault.0.get(&token_key(GITHUB)).await.unwrap();
            assert_eq!(
                stored.as_deref().map(|b| &b[..]),
                prior.map(str::as_bytes),
                "{prior:?}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_vault_read_never_echoes_the_backend_detail() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();

        let scratch = Scratch::new("get-fails");
        let vault = Arc::new(GetFails(MemoryVault::new()));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(scratch.0.join("state")).with_credentials(CredentialConfig {
                vault: Some(vault.clone()),
                ..Default::default()
            }),
        )
        .unwrap();

        for status in [
            forge_credential_status(&daemon, GITHUB).await,
            github::credential_status(&daemon).await,
            PrSync::new(Arc::new(NoForge), vault.clone())
                .credential_status()
                .await,
        ] {
            let ForgeCredentialStatus::VaultError(message) = status else {
                panic!("expected VaultError, got {status:?}");
            };
            assert!(!message.contains(BACKEND_DETAIL), "{message}");
        }

        let sync = PrSync::new(Arc::new(NoForge), vault);
        assert!(sync.token().await.is_none());

        let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert!(
            logs.contains("forge credential unavailable: vault read failed"),
            "{logs}"
        );
        assert!(!logs.contains(BACKEND_DETAIL), "{logs}");
    }

    #[test]
    fn a_conflict_backs_off_only_its_pr() {
        assert_eq!(
            scope_of(&ForgeError::Conflict("stale".into()), "o/r", "pr-1"),
            Scope::Pr("pr-1".into())
        );
        assert!(!retryable(&ForgeError::Conflict("stale".into())));
        assert!(retryable(&ForgeError::Unauthorized));
    }

    #[test]
    fn file_ids_stay_bounded_and_distinct() {
        let long_pr = "p".repeat(300);
        let long_path = "d/".repeat(2000);
        let id = file_id(&long_pr, &long_path);
        assert!(
            id.len() <= 256 && format!("{id}:h:99999").len() <= 256,
            "{id}"
        );
        assert_ne!(file_id("pr-a", "x"), file_id("pr-a", "y"));
        assert_ne!(file_id(&long_pr, "x"), file_id(&format!("{long_pr}q"), "x"));
        assert_eq!(file_id("pr-a", "x"), file_id("pr-a", "x"));
    }

    const LANE: &str = crate::fixture::ids::NODE_MAP_VIEW;
    const PR: &str = crate::fixture::ids::PR_248;
    const HEAD: &str = crate::fixture::ids::HEAD_248;
    const SLUG: &str = "acme/atlas-app";

    #[derive(Default)]
    struct Recorder {
        merges: std::sync::Mutex<Vec<(String, u64, String)>>,
        approvals: std::sync::Mutex<Vec<String>>,
        merge_answers: std::sync::Mutex<Vec<Result<ForgeMergeOutcome, ForgeError>>>,
        approve_answer: std::sync::Mutex<Option<ForgeError>>,
        pull_answer: std::sync::Mutex<Option<ForgePr>>,
    }

    impl ForgeClient for Recorder {
        fn pull_request<'a>(
            &'a self,
            _: &'a ForgeToken,
            _: &'a str,
            _: u64,
        ) -> crate::Io<'a, Result<ForgePr, ForgeError>> {
            let answer = self
                .pull_answer
                .lock()
                .unwrap()
                .clone()
                .ok_or(ForgeError::NotFound);
            Box::pin(async move { answer })
        }

        fn merge_pr<'a>(
            &'a self,
            _: &'a ForgeToken,
            repo_id: &'a str,
            number: u64,
            head_sha: &'a str,
        ) -> crate::Io<'a, Result<ForgeMergeOutcome, ForgeError>> {
            self.merges
                .lock()
                .unwrap()
                .push((repo_id.to_owned(), number, head_sha.to_owned()));
            let answer = self.merge_answers.lock().unwrap().remove(0);
            Box::pin(async move { answer })
        }

        fn approve_pr<'a>(
            &'a self,
            _: &'a ForgeToken,
            _: &'a str,
            _: u64,
            head_sha: &'a str,
        ) -> crate::Io<'a, Result<(), ForgeError>> {
            self.approvals.lock().unwrap().push(head_sha.to_owned());
            let answer = self.approve_answer.lock().unwrap().clone();
            Box::pin(async move { answer.map_or(Ok(()), Err) })
        }
    }

    async fn seeded(label: &str) -> (Scratch, Arc<AkortDaemon>, Arc<MemoryVault>) {
        let scratch = Scratch::new(label);
        let daemon =
            AkortDaemon::open(DaemonConfig::new(scratch.0.join("state")).with_atlas_seed())
                .unwrap();
        let vault = Arc::new(MemoryVault::new());
        vault
            .put(&token_key(GITHUB), TOKEN.as_bytes())
            .await
            .unwrap();
        (scratch, daemon, vault)
    }

    async fn edit(daemon: &AkortDaemon, f: impl FnOnce(&mut Tx) + Send + 'static) {
        daemon
            .host(move |tx| {
                f(tx);
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
    }

    fn landing_key(head: &str) -> String {
        format!("land:{SLUG}:248:{head}")
    }

    /// Triages the seed's follow-up findings and passes its checks, so the lane has no landing blocker.
    fn clear_lane_blockers(tx: &mut Tx) {
        let findings: Vec<String> = tx.rows::<v1::Finding>().keys().cloned().collect();
        for id in findings {
            tx.remove::<v1::Finding>(&id);
        }
        let checks: Vec<v1::PrCheck> = tx.rows::<v1::PrCheck>().values().cloned().collect();
        for mut check in checks {
            check.status = Some(CheckStatus::Success as i32);
            bump(&mut check.r#ref);
            tx.put(check);
        }
    }

    /// Points the PR at a GitHub slug, clears the lane's blockers and stages a landing at `head` with the given stage states.
    async fn stage(daemon: &AkortDaemon, head: &str, states: [v1::LandingStageState; 3]) {
        let key = landing_key(head);
        let head = head.to_owned();
        edit(daemon, move |tx| {
            clear_lane_blockers(tx);
            let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
            pr.repo_id = SLUG.to_owned();
            tx.put(pr);
            let kinds = [
                v1::LandingStageKind::Verify,
                v1::LandingStageKind::Merge,
                v1::LandingStageKind::Cleanup,
            ];
            for (ordinal, (kind, state)) in kinds.into_iter().zip(states).enumerate() {
                let id = format!("{key}:{ordinal}");
                tx.put(v1::LandingStage {
                    r#ref: Some(tx.make_ref("landing_stages", &id, 1)),
                    lane_id: LANE.to_owned(),
                    repo_id: SLUG.to_owned(),
                    kind: Some(kind as i32),
                    state: Some(state as i32),
                    head_sha: head.clone(),
                    receipt_ref: None,
                });
            }
            tx.enqueue(
                key.clone(),
                OUTBOX_KIND_LAND_LANE,
                ("plan_nodes", LANE),
                head.as_bytes().to_vec(),
            );
        })
        .await;
    }

    fn stage_states(daemon: &AkortDaemon, head: &str) -> Vec<Option<i32>> {
        let key = landing_key(head);
        daemon.read(move |s| {
            (0..3)
                .map(|i| {
                    s.get::<v1::LandingStage>(&format!("{key}:{i}"))
                        .and_then(|stage| stage.state)
                })
                .collect()
        })
    }

    async fn outbox_state(daemon: &AkortDaemon, key: &str) -> Option<String> {
        let key = key.to_owned();
        daemon
            .query_ledger(move |sql| {
                sql.query_row(
                    "SELECT state FROM outbox WHERE intent_key = ?1",
                    params![key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(Into::into)
            })
            .await
            .unwrap()
    }

    fn queue_state(daemon: &AkortDaemon) -> Option<i32> {
        daemon.read(|s| s.get::<v1::PullRequest>(PR).and_then(|pr| pr.queue_state))
    }

    const P: v1::LandingStageState = v1::LandingStageState::Pending;
    const OK: i32 = v1::LandingStageState::Succeeded as i32;
    const FAILED: i32 = v1::LandingStageState::Failed as i32;

    #[tokio::test]
    async fn a_verified_landing_merges_at_its_head_and_cleans_up() {
        let (_s, daemon, vault) = seeded("land-merge").await;
        stage(&daemon, HEAD, [v1::LandingStageState::Succeeded, P, P]).await;
        let forge = Recorder::default();
        forge.merge_answers.lock().unwrap().extend([
            Err(ForgeError::Transient("HTTP 502".into())),
            Ok(ForgeMergeOutcome::Merged),
        ]);

        let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                retryable: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
            Some("pending")
        );
        assert_eq!(
            queue_state(&daemon),
            Some(v1::MergeQueueState::Merging as i32)
        );

        let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                completed: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            *forge.merges.lock().unwrap(),
            vec![(SLUG.to_owned(), 248, HEAD.to_owned()); 2],
            "every attempt is bound to the landing head"
        );
        assert_eq!(stage_states(&daemon, HEAD), vec![Some(OK); 3]);
        assert_eq!(
            queue_state(&daemon),
            Some(v1::MergeQueueState::Merged as i32)
        );
        assert_eq!(
            outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
            Some("done")
        );
        let (done, locks) = daemon.read(|s| {
            (
                s.internal
                    .nodes
                    .get(LANE)
                    .is_some_and(|m| m.done && !m.running),
                s.tables
                    .file_locks
                    .values()
                    .filter(|l| l.holder_lane_id == LANE)
                    .count(),
            )
        });
        assert!(done, "cleanup completes the lane");
        assert_eq!(locks, 0, "cleanup releases the lane's locks");

        let again = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(again, ForgeOutboxReport::default());
        assert_eq!(
            forge.merges.lock().unwrap().len(),
            2,
            "a settled landing never merges again"
        );
    }

    #[tokio::test]
    async fn a_refused_merge_fails_the_stage_and_the_queue() {
        let (_s, daemon, vault) = seeded("land-conflict").await;
        stage(&daemon, HEAD, [v1::LandingStageState::Succeeded, P, P]).await;
        let forge = Recorder::default();
        forge
            .merge_answers
            .lock()
            .unwrap()
            .push(Err(ForgeError::Conflict("head sha mismatch".into())));

        let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                failed: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            stage_states(&daemon, HEAD),
            vec![Some(OK), Some(FAILED), Some(P as i32)]
        );
        assert_eq!(
            queue_state(&daemon),
            Some(v1::MergeQueueState::Failed as i32)
        );
        assert_eq!(
            outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
            Some("done")
        );
    }

    #[tokio::test]
    async fn an_unverified_landing_never_reaches_the_forge() {
        let (_s, daemon, vault) = seeded("land-blocked").await;
        stage(&daemon, HEAD, [P, P, P]).await;
        edit(&daemon, |tx| {
            let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
            pr.unresolved_count = 1;
            tx.put(pr);
        })
        .await;
        let forge = Recorder::default();

        let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                failed: 1,
                ..Default::default()
            }
        );
        assert!(forge.merges.lock().unwrap().is_empty());
        assert_eq!(stage_states(&daemon, HEAD)[0], Some(FAILED));
        assert_eq!(
            queue_state(&daemon),
            Some(v1::MergeQueueState::Failed as i32)
        );
    }

    #[tokio::test]
    async fn a_moved_head_fails_the_landing_and_a_merged_pr_settles_without_a_call() {
        let (_s, daemon, vault) = seeded("land-stale").await;
        stage(&daemon, "c0ffee9", [P, P, P]).await;
        let forge = Recorder::default();
        let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                failed: 1,
                ..Default::default()
            }
        );
        assert_eq!(stage_states(&daemon, "c0ffee9"), vec![Some(FAILED); 3]);

        let (_s2, daemon, vault) = seeded("land-merged").await;
        stage(&daemon, HEAD, [P, P, P]).await;
        edit(&daemon, |tx| set_queue(tx, PR, v1::MergeQueueState::Merged)).await;
        let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                completed: 1,
                ..Default::default()
            }
        );
        assert_eq!(stage_states(&daemon, HEAD), vec![Some(OK); 3]);
        assert!(forge.merges.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn forge_writes_send_only_at_the_current_head_and_retry_transients() {
        let (_s, daemon, vault) = seeded("forge-approve").await;
        edit(&daemon, |tx| {
            let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
            pr.repo_id = SLUG.to_owned();
            pr.approved_head_sha = Some(HEAD.to_owned());
            tx.put(pr);
            for (key, head) in [("approve-current", HEAD), ("approve-stale", "c0ffee9")] {
                let payload = ForgeApprovePayload {
                    pr_id: PR.to_owned(),
                    head_sha: head.to_owned(),
                };
                tx.enqueue(
                    key,
                    OUTBOX_KIND_FORGE_APPROVE,
                    ("prs", PR),
                    serde_json::to_vec(&payload).unwrap(),
                );
            }
        })
        .await;
        let forge = Recorder::default();
        *forge.approve_answer.lock().unwrap() = Some(ForgeError::RateLimited {
            after: None,
            until: None,
        });

        let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                failed: 1,
                retryable: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            outbox_state(&daemon, "approve-stale").await.as_deref(),
            Some("done")
        );
        assert_eq!(
            outbox_state(&daemon, "approve-current").await.as_deref(),
            Some("pending")
        );

        *forge.approve_answer.lock().unwrap() = None;
        let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                completed: 1,
                ..Default::default()
            }
        );
        assert_eq!(*forge.approvals.lock().unwrap(), vec![HEAD.to_owned(); 2]);
    }

    #[tokio::test]
    async fn without_a_token_the_drain_touches_nothing() {
        let (_s, daemon, _vault) = seeded("forge-no-token").await;
        stage(&daemon, HEAD, [v1::LandingStageState::Succeeded, P, P]).await;
        let forge = Recorder::default();
        let report = drain_forge_outbox(&daemon, &forge, &MemoryVault::new())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                retryable: 1,
                ..Default::default()
            }
        );
        assert!(forge.merges.lock().unwrap().is_empty());
        assert_eq!(
            outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
            Some("pending")
        );
        assert_eq!(stage_states(&daemon, HEAD)[1], Some(P as i32));
        assert_eq!(
            drain_default_github_outbox(&daemon).await.unwrap(),
            ForgeOutboxReport::default()
        );
    }

    fn changed(path: &str, bodies: &[&str]) -> ForgeChangedFile {
        ForgeChangedFile {
            path: path.to_owned(),
            old_path: None,
            change_kind: v1::FileChangeKind::Modified,
            additions: 1,
            deletions: 0,
            hunks: bodies
                .iter()
                .map(|body| ForgeHunk {
                    old_start: 1,
                    old_lines: 1,
                    new_start: 1,
                    new_lines: 2,
                    body: (*body).to_owned(),
                })
                .collect(),
        }
    }

    async fn projection(daemon: &AkortDaemon) -> (i64, i64, Vec<String>) {
        daemon
            .query_ledger(|sql| {
                let files: i64 =
                    sql.query_row("SELECT COUNT(*) FROM pr_changes WHERE pr_id = ?1", [PR], |r| r.get(0))?;
                let hunks: i64 =
                    sql.query_row("SELECT COUNT(*) FROM pr_hunks WHERE pr_id = ?1", [PR], |r| r.get(0))?;
                let mut stmt = sql.prepare(
                    "SELECT body_ref_id FROM pr_hunks WHERE pr_id = ?1 AND body_ref_id != '' ORDER BY hunk_id",
                )?;
                let refs = stmt
                    .query_map([PR], |r| r.get(0))?
                    .collect::<Result<Vec<String>, _>>()?;
                Ok((files, hunks, refs))
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn pr_files_project_once_and_clear_with_their_bodies() {
        let (_s, daemon, _vault) = seeded("pr-files").await;
        edit(&daemon, |tx| {
            let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
            pr.watched = true;
            tx.put(pr);
        })
        .await;
        let files = vec![
            changed("src/b.rs", &["@@ -1 +1,2 @@\n x\n+y\n", ""]),
            changed("src/a.rs", &[]),
        ];
        let observed = ForgePr {
            state: ForgePrState::Open,
            head_sha: HEAD.to_owned(),
            checks: Ok(Vec::new()),
        };
        observe_with_files(&daemon, PR, &observed, Some(&files))
            .await
            .unwrap();
        let (count, hunks, refs) = projection(&daemon).await;
        assert_eq!((count, hunks, refs.len()), (2, 2, 1));
        let artifact = refs[0].clone();
        let revision = |daemon: &AkortDaemon, id: String| {
            daemon.read(move |s| {
                s.get::<v1::Artifact>(&id)
                    .and_then(|a| a.r#ref.clone())
                    .map(|r| r.revision)
            })
        };
        assert_eq!(revision(&daemon, artifact.clone()), Some(1));

        observe_with_files(&daemon, PR, &observed, Some(&files))
            .await
            .unwrap();
        assert_eq!(
            revision(&daemon, artifact.clone()),
            Some(1),
            "an unchanged listing writes nothing"
        );

        let edited = vec![changed("src/b.rs", &["@@ -1 +1,2 @@\n x\n+z\n"])];
        observe_with_files(&daemon, PR, &observed, Some(&edited))
            .await
            .unwrap();
        assert_eq!(projection(&daemon).await, (1, 1, vec![artifact.clone()]));
        assert_eq!(
            revision(&daemon, artifact.clone()),
            Some(2),
            "a changed body is rewritten"
        );

        edit(&daemon, |tx| clear_pr_files(tx, PR).unwrap()).await;
        assert_eq!(projection(&daemon).await, (0, 0, Vec::new()));
        assert_eq!(revision(&daemon, artifact.clone()), None);
        let chunk = format!("{artifact}/0");
        assert!(daemon.read(move |s| s.get::<v1::Chunk>(&chunk).is_none()));
    }

    #[tokio::test]
    async fn a_retried_merge_reverifies_blockers_at_the_same_head() {
        let (_s, daemon, vault) = seeded("land-reverify").await;
        stage(&daemon, HEAD, [v1::LandingStageState::Succeeded, P, P]).await;
        edit(&daemon, |tx| {
            let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
            pr.unresolved_count = 1;
            tx.put(pr);
        })
        .await;
        let forge = Recorder::default();
        let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                failed: 1,
                ..Default::default()
            }
        );
        assert!(forge.merges.lock().unwrap().is_empty());
        assert_eq!(
            stage_states(&daemon, HEAD),
            vec![Some(OK), Some(FAILED), Some(P as i32)]
        );
        assert_eq!(
            queue_state(&daemon),
            Some(v1::MergeQueueState::Failed as i32)
        );
    }

    #[tokio::test]
    async fn a_queued_merge_whose_head_moved_fails_instead_of_waiting() {
        let (_s, daemon, vault) = seeded("land-queued-drift").await;
        stage(
            &daemon,
            HEAD,
            [
                v1::LandingStageState::Succeeded,
                v1::LandingStageState::Running,
                P,
            ],
        )
        .await;
        edit(&daemon, |tx| set_queue(tx, PR, v1::MergeQueueState::Queued)).await;
        let forge = Recorder::default();
        *forge.pull_answer.lock().unwrap() = Some(ForgePr {
            state: ForgePrState::Open,
            head_sha: "c0ffee9".to_owned(),
            checks: Ok(Vec::new()),
        });
        let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                failed: 1,
                ..Default::default()
            }
        );
        assert!(forge.merges.lock().unwrap().is_empty());
        assert_eq!(stage_states(&daemon, HEAD)[1], Some(FAILED));
    }

    #[tokio::test]
    async fn a_stale_merge_failure_leaves_the_new_heads_queue_alone() {
        let (_s, daemon, _vault) = seeded("land-stale-fail").await;
        stage(&daemon, HEAD, [v1::LandingStageState::Succeeded, P, P]).await;
        let row = daemon
            .query_ledger(|sql| open_forge_rows(sql).map_err(Into::into))
            .await
            .unwrap()
            .remove(0);
        let job = daemon
            .host(move |tx| prepare_landing(tx, &row))
            .await
            .unwrap()
            .unwrap();
        let Prep::Run(job) = job else {
            panic!("the landing should reach the forge");
        };
        edit(&daemon, |tx| {
            update_pr(tx, PR, |pr| {
                pr.head_sha = "c0ffee9".to_owned();
                true
            });
            set_queue(tx, PR, v1::MergeQueueState::Queued);
        })
        .await;
        let step = daemon
            .host(move |tx| {
                settle_merge(
                    tx,
                    &job,
                    Err(ForgeError::Conflict("head sha mismatch".into())),
                )
            })
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(step, Step::Failed));
        assert_eq!(
            queue_state(&daemon),
            Some(v1::MergeQueueState::Queued as i32)
        );
    }

    const UPSTREAM: &str = crate::fixture::ids::NODE_POSITION_EVENT;
    const FULL_HEAD: &str = "b21a4dcb21a4dcb21a4dcb21a4dcb21a4dcb21a4";

    /// Gives the lane one settled speculative dep, proven at `head`.
    fn oblige(tx: &mut Tx, head: &str) {
        use crate::plan_engine::pipelining::{
            Proof, ReconcileState, SpeculativeDep, Upstream, store,
        };
        let base = "1".repeat(40);
        let dep = SpeculativeDep {
            base_sha: base.clone(),
            consumed_contracts: BTreeMap::new(),
            final_sha: Some(base.clone()),
            proof: Some(Proof {
                upstream_sha: base,
                tip: head.to_owned(),
            }),
            bump: None,
            state: ReconcileState::Clean,
        };
        store::put_upstream(tx, LANE, UPSTREAM, Upstream::Speculative(dep)).unwrap();
    }

    fn fail_a_check(tx: &mut Tx) {
        let mut check = tx
            .rows::<v1::PrCheck>()
            .values()
            .find(|check| check.pr_id == PR)
            .cloned()
            .unwrap();
        check.status = Some(CheckStatus::Failure as i32);
        bump(&mut check.r#ref);
        tx.put(check);
    }

    fn lane_done(daemon: &AkortDaemon) -> bool {
        daemon.read(|s| s.internal.nodes[LANE].done)
    }

    async fn drain(daemon: &AkortDaemon, forge: &Recorder, vault: &MemoryVault) {
        drain_forge_outbox(daemon, forge, vault).await.unwrap();
    }

    async fn retry_stage(daemon: &AkortDaemon, id: String) {
        daemon
            .host(move |tx| {
                let request = v1::RetryLandingRequest {
                    meta: Some(v1::CommandMeta {
                        target: Some(v1::Target {
                            node_id: Some(LANE.to_owned()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    stage_receipt: Some(tx.make_ref("landing_stages", &id, 0)),
                };
                crate::plan_engine::retry_landing(tx, &request).map(drop)
            })
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn an_outside_merge_leaves_an_obliged_lane_open_until_its_gate_passes() {
        for obliged in [false, true] {
            let (_s, daemon, vault) = seeded("land-outside").await;
            stage(&daemon, HEAD, [P, P, P]).await;
            edit(&daemon, move |tx| {
                if obliged {
                    oblige(tx, HEAD);
                }
                fail_a_check(tx);
                set_queue(tx, PR, v1::MergeQueueState::Merged);
            })
            .await;
            let forge = Recorder::default();
            drain(&daemon, &forge, &vault).await;
            assert_eq!(
                lane_done(&daemon),
                !obliged,
                "only a lane with obligations is held to the full gate"
            );
            let cleanup = if obliged { FAILED } else { OK };
            assert_eq!(
                stage_states(&daemon, HEAD),
                vec![Some(OK), Some(OK), Some(cleanup)],
                "the merge is recorded either way"
            );
            assert_eq!(
                outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
                Some("done")
            );
            if obliged {
                edit(&daemon, clear_lane_blockers).await;
                retry_stage(&daemon, format!("{}:2", landing_key(HEAD))).await;
                drain(&daemon, &forge, &vault).await;
                assert!(lane_done(&daemon), "supplied evidence finishes the landing");
                assert_eq!(stage_states(&daemon, HEAD), vec![Some(OK); 3]);
            }
            assert!(forge.merges.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_gate_lost_during_the_merge_call_records_the_merge_and_keeps_the_lane_open() {
        for obliged in [false, true] {
            let (_s, daemon, _vault) = seeded("land-lost-gate").await;
            stage(&daemon, HEAD, [P, P, P]).await;
            if obliged {
                edit(&daemon, |tx| oblige(tx, HEAD)).await;
            }
            let row = daemon
                .query_ledger(|sql| open_forge_rows(sql).map_err(Into::into))
                .await
                .unwrap()
                .remove(0);
            let prepared = daemon
                .host(move |tx| prepare_landing(tx, &row))
                .await
                .unwrap()
                .unwrap();
            let Prep::Run(job) = prepared else {
                panic!("a settled lane reaches the forge");
            };
            edit(&daemon, fail_a_check).await;
            let step = daemon
                .host(move |tx| settle_merge(tx, &job, Ok(ForgeMergeOutcome::Merged)))
                .await
                .unwrap()
                .unwrap();
            let (expected, cleanup) = if obliged {
                (Step::Failed, FAILED)
            } else {
                (Step::Completed, OK)
            };
            assert_eq!(step, expected);
            assert_eq!(lane_done(&daemon), !obliged);
            assert_eq!(
                stage_states(&daemon, HEAD),
                vec![Some(OK), Some(OK), Some(cleanup)]
            );
            assert_eq!(
                queue_state(&daemon),
                Some(v1::MergeQueueState::Merged as i32)
            );
            assert_eq!(
                outbox_state(&daemon, &landing_key(HEAD)).await.as_deref(),
                Some("done")
            );
        }
    }

    #[tokio::test]
    async fn a_superseded_landing_records_its_merge_and_only_the_new_pr_lands_the_lane() {
        const NEXT: &str = "pr-100";
        let next_key = format!("land:{SLUG}:249:{HEAD}");
        let (_s, daemon, vault) = seeded("land-superseded").await;
        stage(&daemon, HEAD, [P, P, P]).await;
        edit(&daemon, |tx| {
            oblige(tx, HEAD);
            let mut next = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
            next.r#ref = Some(tx.make_ref("prs", NEXT, 1));
            next.number = 249;
            next.queue_state = Some(v1::MergeQueueState::NotQueued as i32);
            tx.put(next);
            observe_check(tx, NEXT, "build", HEAD, CheckStatus::Success).unwrap();
            set_queue(tx, PR, v1::MergeQueueState::Merged);
        })
        .await;
        let forge = Recorder::default();
        drain(&daemon, &forge, &vault).await;
        let recorded = vec![Some(FAILED), Some(OK), Some(FAILED)];
        assert_eq!(stage_states(&daemon, HEAD), recorded);
        retry_stage(&daemon, format!("{}:2", landing_key(HEAD))).await;
        drain(&daemon, &forge, &vault).await;
        assert_eq!(
            stage_states(&daemon, HEAD),
            recorded,
            "a retry changes nothing"
        );
        assert!(!lane_done(&daemon));
        assert!(forge.merges.lock().unwrap().is_empty());

        let key = next_key.clone();
        edit(&daemon, move |tx| {
            for ordinal in 0..3 {
                let mut stage = tx
                    .get::<v1::LandingStage>(&format!("{}:{ordinal}", landing_key(HEAD)))
                    .cloned()
                    .unwrap();
                stage.r#ref = Some(tx.make_ref("landing_stages", &format!("{key}:{ordinal}"), 1));
                stage.state = Some(P as i32);
                tx.put(stage);
            }
            tx.enqueue(
                key,
                OUTBOX_KIND_LAND_LANE,
                ("plan_nodes", LANE),
                HEAD.as_bytes().to_vec(),
            );
        })
        .await;
        forge
            .merge_answers
            .lock()
            .unwrap()
            .push(Ok(ForgeMergeOutcome::Merged));
        drain(&daemon, &forge, &vault).await;
        assert_eq!(
            *forge.merges.lock().unwrap(),
            vec![(SLUG.to_owned(), 249, HEAD.to_owned())]
        );
        assert!(lane_done(&daemon));
        assert_eq!(
            outbox_state(&daemon, &next_key).await.as_deref(),
            Some("done")
        );
        assert_eq!(stage_states(&daemon, HEAD), recorded);
    }

    #[tokio::test]
    async fn a_landing_records_the_branch_head_as_the_final_sha() {
        use crate::plan_engine::pipelining::{
            CodeReady, ReconcileState, SpeculativeDep, Upstream, store,
        };
        const DEPENDENT: &str = crate::fixture::ids::NODE_ROUTE_REPLAY;
        for awaited in [false, true] {
            let (_s, daemon, vault) = seeded("land-final-sha").await;
            stage(&daemon, FULL_HEAD, [P, P, P]).await;
            edit(&daemon, move |tx| {
                update_pr(tx, PR, |pr| {
                    pr.head_sha = FULL_HEAD.to_owned();
                    true
                });
                let checks: Vec<v1::PrCheck> = tx.rows::<v1::PrCheck>().values().cloned().collect();
                for mut check in checks {
                    check.head_sha = FULL_HEAD.to_owned();
                    tx.put(check);
                }
                let mut node = tx.get::<v1::PlanNode>(LANE).cloned().unwrap();
                node.reviewed_sha = Some(FULL_HEAD.to_owned());
                tx.put(node);
                tx.internal().nodes.modify(LANE, |meta| {
                    meta.attestation.as_mut().unwrap().head_sha = FULL_HEAD.to_owned();
                });
                let mark = CodeReady {
                    code_ready: true,
                    sha: "1".repeat(40),
                    branch: None,
                    final_sha: None,
                };
                store::put_mark(tx, LANE, mark).unwrap();
                if !awaited {
                    return;
                }
                let dep = SpeculativeDep {
                    base_sha: "1".repeat(40),
                    consumed_contracts: BTreeMap::new(),
                    final_sha: None,
                    proof: None,
                    bump: None,
                    state: ReconcileState::None,
                };
                store::put_upstream(tx, DEPENDENT, LANE, Upstream::Speculative(dep)).unwrap();
            })
            .await;
            let forge = Recorder::default();
            forge
                .merge_answers
                .lock()
                .unwrap()
                .push(Ok(ForgeMergeOutcome::Merged));
            drain(&daemon, &forge, &vault).await;
            assert!(lane_done(&daemon));
            let (marked, owed) = daemon.read(|s| {
                let pipelining = &s.internal.pipelining;
                let owed = pipelining
                    .deps_of(DEPENDENT)
                    .next()
                    .map(|(_, dep)| dep.clone());
                (pipelining.mark(LANE).unwrap().final_sha.clone(), owed)
            });
            assert_eq!(marked.as_deref(), Some(FULL_HEAD));
            let expected = awaited.then(|| (Some(FULL_HEAD.to_owned()), ReconcileState::None));
            assert_eq!(owed.map(|dep| (dep.final_sha, dep.state)), expected);
        }
    }

    #[tokio::test]
    async fn a_withdrawn_approval_is_retired_without_reaching_the_forge() {
        let (_s, daemon, vault) = seeded("forge-approve-withdrawn").await;
        edit(&daemon, |tx| {
            let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
            pr.repo_id = SLUG.to_owned();
            pr.approved_head_sha = None;
            tx.put(pr);
            let payload = ForgeApprovePayload {
                pr_id: PR.to_owned(),
                head_sha: HEAD.to_owned(),
            };
            tx.enqueue(
                "approve-withdrawn",
                OUTBOX_KIND_FORGE_APPROVE,
                ("prs", PR),
                serde_json::to_vec(&payload).unwrap(),
            );
        })
        .await;
        let forge = Recorder::default();
        let report = drain_forge_outbox(&daemon, &forge, vault.as_ref())
            .await
            .unwrap();
        assert_eq!(
            report,
            ForgeOutboxReport {
                failed: 1,
                ..Default::default()
            }
        );
        assert!(forge.approvals.lock().unwrap().is_empty());
        assert_eq!(
            outbox_state(&daemon, "approve-withdrawn").await.as_deref(),
            Some("done")
        );
    }

    #[tokio::test]
    async fn clearing_pr_files_keeps_referenced_and_foreign_artifacts() {
        let (_s, daemon, _vault) = seeded("pr-files-shared").await;
        edit(&daemon, |tx| {
            let mut pr = tx.get::<v1::PullRequest>(PR).cloned().unwrap();
            pr.watched = true;
            tx.put(pr);
        })
        .await;
        let files = vec![changed("src/b.rs", &["@@ -1 +1,2 @@\n x\n+y\n"])];
        let observed = ForgePr {
            state: ForgePrState::Open,
            head_sha: HEAD.to_owned(),
            checks: Ok(Vec::new()),
        };
        observe_with_files(&daemon, PR, &observed, Some(&files))
            .await
            .unwrap();
        let artifact = projection(&daemon).await.2[0].clone();
        let attached = artifact.clone();
        edit(&daemon, move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO transcript_attachments (item_id, ordinal, artifact_id, media_type, size_bytes, sha256, created_at_ms)
                     VALUES ('item-1', 0, ?1, 'text/x-diff', 1, ?2, 0)",
                    params![attached, "0".repeat(64)],
                )
                .unwrap();
            clear_pr_files(tx, PR).unwrap();
        })
        .await;
        let kept = artifact.clone();
        assert!(
            daemon.read(move |s| s.get::<v1::Artifact>(&kept).is_some()),
            "a transcript-attached hunk body survives the clear"
        );
        observe_with_files(&daemon, PR, &observed, Some(&files))
            .await
            .unwrap();
        let rev = artifact.clone();
        assert_eq!(
            daemon.read(move |s| s
                .get::<v1::Artifact>(&rev)
                .and_then(|a| a.r#ref.clone())
                .map(|r| r.revision)),
            Some(2),
            "re-projecting a kept body advances its revision"
        );

        let foreign = "foreign-diff".to_owned();
        let minted = foreign.clone();
        edit(&daemon, move |tx| {
            tx.put(v1::Artifact {
                r#ref: Some(tx.make_ref("artifacts", &minted, 1)),
                source_revision: String::new(),
                digest: sha256_prefixed(b"x"),
                media_type: "text/x-diff".to_owned(),
                size_bytes: 1,
                author_id: "host".to_owned(),
            });
        })
        .await;
        let pointed = foreign.clone();
        edit(&daemon, move |tx| {
            tx.sql
                .execute(
                    "UPDATE pr_hunks SET body_ref_id = ?2 WHERE pr_id = ?1",
                    params![PR, pointed],
                )
                .unwrap();
            clear_pr_files(tx, PR).unwrap();
        })
        .await;
        assert!(
            daemon.read(move |s| s.get::<v1::Artifact>(&foreign).is_some()),
            "an artifact pr_sync did not mint is never deleted"
        );
    }

    #[tokio::test]
    async fn provisioning_writes_one_versioned_record() {
        let scratch = Scratch::new("one-record");
        let vault = Arc::new(MemoryVault::new());
        let daemon = AkortDaemon::open(
            DaemonConfig::new(scratch.0.join("state")).with_credentials(CredentialConfig {
                vault: Some(vault.clone()),
                ..Default::default()
            }),
        )
        .unwrap();
        let path = scratch.token_file(&format!("{TOKEN}\n"));
        github::provision_token(&daemon, &SecretRef::File(path.clone()))
            .await
            .unwrap();
        let stored = vault.get(&token_key(GITHUB)).await.unwrap().unwrap();
        assert_eq!(
            &stored[..],
            vault_record(&format!("file:{path}"), TOKEN).as_bytes()
        );
    }
}
