use std::sync::Arc;

use tonic::Status;

use akort_daemon_plan_engine::pr_sync::{
    DRAINS, ForgeClient, ForgeOutboxReport, ForgeToken, GITHUB, OUTBOX_KIND_LAND_LANE,
    OUTBOX_KIND_RETRY_LANDING, OutboxRow, POLLERS, Prep, Step, github, load_token, open_forge_rows,
    prepare_landing, prepare_write, run_merge, run_write, settle_merge, settle_write,
};

use crate::daemon::AkortDaemon;
use crate::mesh::SecretVault;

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

/// Whether a [`spawn`] poller is running for `daemon`, so other workers wake it instead of draining themselves.
pub fn has_active_poller(daemon: &AkortDaemon) -> bool {
    POLLERS.lock().contains_key(daemon.state_dir())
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
