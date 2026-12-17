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
use tonic::Status;
use zeroize::Zeroizing;

use crate::Io;
use crate::clock::ts;
use crate::daemon::AkortDaemon;
use crate::error::{Rejection, issue, not_found};
use crate::mesh::SecretVault;
use crate::mission::bump;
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
}

/// The adapter boundary to a forge's PR API.
pub trait ForgeClient: Send + Sync {
    fn pull_request<'a>(
        &'a self,
        token: &'a ForgeToken,
        repo_id: &'a str,
        number: u64,
    ) -> Io<'a, Result<ForgePr, ForgeError>>;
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
        Some(target) => observe_target(daemon, target, pr).await,
        None => Ok(Observed::Gone),
    }
}

async fn observe_target(
    daemon: &AkortDaemon,
    target: Target,
    pr: &ForgePr,
) -> Result<Observed, Status> {
    let pr = pr.clone();
    daemon
        .host(move |tx| apply(tx, &target, &pr))
        .await?
        .map_err(crate::error::issue_status)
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
    let id = format!("check-{pr_id}-{name}");
    let mut check = tx
        .get::<v1::PrCheck>(&id)
        .cloned()
        .unwrap_or_else(|| v1::PrCheck {
            r#ref: Some(tx.make_ref("pr_checks", &id, 0)),
            pr_id: pr_id.to_owned(),
            name: name.to_owned(),
            ..Default::default()
        });
    check.status = Some(status as i32);
    check.head_sha = head_sha.to_owned();
    if log_ref.is_some() {
        check.log_ref = log_ref;
    }
    check.completed_at = completed_at;
    bump(&mut check.r#ref);
    tx.put(check);
    Ok(())
}

/// Provisions configured forge credentials into the host runtime (F264 seam; filled by `w4b-int-pr-sync`).
pub async fn provision_forge_tokens(
    daemon: &AkortDaemon,
    tokens: &BTreeMap<String, crate::state::SecretRef>,
) -> Result<(), String> {
    for (forge, secret_ref) in tokens {
        match forge.as_str() {
            GITHUB => github::provision_token(daemon, secret_ref).await?,
            other => return Err(format!("unsupported forge `{other}`")),
        }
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
        tx.get::<v1::PrCheck>(&format!("check-{pr_id}-{name}"))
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
        let unchanged = tx
            .get::<v1::PrCheck>(&format!("check-{pr_id}-{name}"))
            .is_some_and(|row| row.status == Some(*status as i32) && row.head_sha == head);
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
        ForgeError::NotFound => Scope::Pr(pr_id.to_owned()),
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

    async fn token(&self) -> Option<ForgeToken> {
        match self.vault.get(&token_key(GITHUB)).await {
            Ok(Some(bytes)) => std::str::from_utf8(&bytes)
                .ok()
                .map(|text| ForgeToken::new(text.trim_end_matches(['\r', '\n']))),
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(%error, "forge credential unavailable");
                None
            }
        }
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
                    let outcome = observe_target(daemon, target, &observed).await?;
                    if outcome == (Observed::Merged { newly: true }) {
                        report.merged.push(pr_id.clone());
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

/// Runs [`PrSync::run_once`] every `interval` (floored to [`MIN_POLL_INTERVAL`]) until daemon shutdown.
pub fn spawn(
    daemon: Arc<AkortDaemon>,
    sync: Arc<PrSync>,
    interval: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    let interval = interval.max(MIN_POLL_INTERVAL);
    let mut shutdown = daemon.shutdown_tx.subscribe();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = shutdown.wait_for(|stopped| *stopped) => return,
                _ = ticker.tick() => {}
            }
            if let Err(status) = sync.run_once(&daemon).await {
                tracing::warn!(%status, "PR forge sync round failed; retrying next tick");
            }
        }
    })
}
