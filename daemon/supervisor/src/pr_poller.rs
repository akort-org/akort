use rand::Rng;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_kernel::secret_ref;
use akort_daemon_plan_engine::pr_sync::{
    BASE_BACKOFF, Backoff, FORGE_WAKE, ForgeChangedFile, ForgeClient, ForgeCredentialStatus,
    ForgeError, ForgeOutboxReport, ForgePr, ForgeToken, GITHUB, MAX_BACKOFF, MIN_POLL_INTERVAL,
    Observed, POLLERS, RunReport, SECONDARY_LIMIT_FLOOR, Scope, Target, apply,
    credential_status_in_vault, github, load_token, repo, scope_of, sync_pr_files, write_cursor,
};
use akort_daemon_runtime::mesh::SecretVault;
use akort_proto::v1;
use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;
use tonic::Status;

use crate::bound::forge_outbox::{drain_forge_outbox, host_vault};
use crate::daemon::AkortDaemon;
use crate::state::SecretRef;

/// Resolves `secret_ref` and stores token and provenance as one vault record; errors never echo the reference or token.
pub async fn provision_token(
    daemon: &crate::daemon::AkortDaemon,
    secret_ref: &SecretRef,
) -> Result<(), String> {
    let (source_kind, ref_spec) = match secret_ref {
        SecretRef::Env(name) if akort_daemon_plan_engine::pr_sync::is_valid_env_name(name) => {
            ("env", format!("env:{name}"))
        }
        SecretRef::Env(_) => {
            return Err("github forge token env reference is not a valid variable name".into());
        }
        SecretRef::File(path) if akort_daemon_plan_engine::pr_sync::is_valid_secret_path(path) => {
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
    akort_daemon_plan_engine::pr_sync::validate_token(&token)
        .map_err(|reason| format!("github forge token not provisioned: {reason}"))?;
    let vault = akort_daemon_runtime::bound::forge_outbox::host_vault(daemon).ok_or_else(|| {
        "host credential vault is unavailable; cannot provision github forge token".to_owned()
    })?;
    let record = akort_daemon_plan_engine::pr_sync::vault_record(&ref_spec, &token);
    vault
        .put(
            &akort_daemon_plan_engine::pr_sync::token_key(GITHUB),
            record.as_bytes(),
        )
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
) -> akort_daemon_plan_engine::pr_sync::ForgeCredentialStatus {
    forge_credential_status(daemon, GITHUB).await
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
        provision_token(daemon, secret_ref).await?;
    }
    Ok(())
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

    pub(crate) async fn token(&self) -> Option<ForgeToken> {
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
                    if let Some(root) = akort_daemon_workspace::docs::bound_root(sql, &project)? {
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
    let mut shutdown = daemon.shutdown_receiver();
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
