//! The one owner of the harness catalogue: registers it at boot, follows account commits, and runs model listings.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_mission::harness::catalog_sync::{
    AccountSet, ListingIntent, discovery_accounts, install_listing, needs_sync, pending_listings,
    settle_listing, sync_catalog, sync_harness,
};
use akort_proto::v1;
use akort_proto::v1::event::Change;
use akort_providers::provider::{EndpointSource, ModelListing};
use akort_providers::registry::ProviderRegistry;
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tokio::sync::{oneshot, watch};
use tokio::task::{Id, JoinError, JoinHandle, JoinSet};
use tokio::time::Instant;
use tonic::Status;

use crate::daemon::AkortDaemon;
use crate::process::ProcessHost;
use crate::state::Entity;
use crate::storage::CommitBatch;

mod listing;
use listing::list_models;

const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_CAP: Duration = Duration::from_secs(600);
const MAX_REASON_BYTES: usize = 1024;

/// The running service; `stop` signals it and joins, and it also exits on daemon shutdown.
pub struct HarnessSync {
    stop_tx: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl HarnessSync {
    pub async fn stop(self) {
        let _ = self.stop_tx.send(());
        if let Err(error) = self.task.await
            && error.is_panic()
        {
            tracing::error!(%error, "harness sync service panicked");
        }
    }
}

/// Returns once every installed provider has a harness row with the right connection; listings run after that.
pub async fn start_harness_sync(
    daemon: Arc<AkortDaemon>,
    registry: Arc<ProviderRegistry>,
    host: Arc<dyn ProcessHost>,
    endpoints: Arc<dyn EndpointSource>,
) -> Result<HarnessSync, Status> {
    let commits = crate::internal::commits(&daemon);
    let shutdown = daemon.shutdown_receiver();
    if daemon.read(|state| state.internal.seeded_atlas) {
        tracing::info!("the demo data owns the harness catalogue; no model discovery runs");
    }
    daemon.host(sync_catalog).await?.map_err(|rejection| {
        Status::internal(format!("harness catalogue not synced: {rejection:?}"))
    })?;
    let keys = registry.catalog().entries().iter();
    let lanes = keys
        .map(|entry| (entry.meta.harness_key.to_owned(), Lane::default()))
        .collect();
    let service = Service {
        daemon,
        registry,
        host,
        endpoints,
        lanes,
        taken: BTreeSet::new(),
        runs: JoinSet::new(),
    };
    let (stop_tx, stop_rx) = oneshot::channel();
    let task = tokio::spawn(service.run(commits, shutdown, stop_rx));
    Ok(HarnessSync { stop_tx, task })
}

/// What the service knows of one harness.
#[derive(Default)]
struct Lane {
    run: Option<Run>,
    /// Requests that arrived after the current run started; the next one answers them all.
    waiting: Vec<ListingIntent>,
    /// The accounts of the last installed listing.
    listed: Option<AccountSet>,
    failed: Option<FailedRun>,
}

struct Run {
    task: Id,
    accounts: AccountSet,
    intents: Vec<ListingIntent>,
}

struct FailedRun {
    accounts: AccountSet,
    attempts: u32,
    retry_at: Instant,
}

enum Ended {
    Installed,
    /// The accounts changed while it ran, so it answers nobody.
    Stale,
    Failed(String),
}

struct Service {
    daemon: Arc<AkortDaemon>,
    registry: Arc<ProviderRegistry>,
    host: Arc<dyn ProcessHost>,
    endpoints: Arc<dyn EndpointSource>,
    lanes: BTreeMap<String, Lane>,
    /// Intent keys of the requests held in a lane.
    taken: BTreeSet<String>,
    runs: JoinSet<Result<ModelListing, String>>,
}

impl Service {
    async fn run(
        mut self,
        mut commits: Receiver<Arc<CommitBatch>>,
        mut shutdown: watch::Receiver<bool>,
        mut stop_rx: oneshot::Receiver<()>,
    ) {
        self.resync().await;
        loop {
            let retry_at = self.next_retry();
            tokio::select! {
                _ = &mut stop_rx => break,
                _ = async { let _ = shutdown.wait_for(|stopped| *stopped).await; } => break,
                Some(ended) = self.runs.join_next_with_id() => self.finish(ended).await,
                () = sleep_until(retry_at) => self.consider_all().await,
                received = commits.recv() => match received {
                    Ok(batch) => self.follow(&batch).await,
                    Err(RecvError::Lagged(_)) => self.resync().await,
                    Err(RecvError::Closed) => break,
                },
            }
        }
        self.runs.shutdown().await;
    }

    async fn resync(&mut self) {
        for key in self.keys() {
            self.sync(&key).await;
        }
        self.take_requests().await;
        self.consider_all().await;
    }

    async fn follow(&mut self, batch: &CommitBatch) {
        let mut touched = BTreeSet::new();
        let mut asked = false;
        for (_, event, _) in &batch.events {
            match &event.change {
                Some(Change::Account(account)) => {
                    touched.insert(account.harness_key.clone());
                }
                // A deletion does not say whose account it was.
                Some(Change::Deleted(gone)) if gone.kind == v1::Account::KIND => {
                    touched.extend(self.keys());
                }
                Some(Change::Receipt(receipt)) => asked |= accepts_a_listing(receipt),
                _ => {}
            }
        }
        for key in touched {
            if self.lanes.contains_key(&key) {
                self.sync(&key).await;
                self.consider(&key).await;
            }
        }
        if asked {
            self.take_requests().await;
            self.consider_all().await;
        }
    }

    fn keys(&self) -> Vec<String> {
        self.lanes.keys().cloned().collect()
    }

    fn next_retry(&self) -> Option<Instant> {
        self.lanes
            .values()
            .filter(|lane| lane.run.is_none())
            .filter_map(|lane| Some(lane.failed.as_ref()?.retry_at))
            .min()
    }

    async fn sync(&self, key: &str) {
        if !self.daemon.read(|state| needs_sync(state, key)) {
            return;
        }
        let harness_key = key.to_owned();
        let synced = self
            .daemon
            .host(move |tx| sync_harness(tx, &harness_key))
            .await;
        if let Some(reason) = refusal(synced) {
            tracing::warn!(harness_key = key, %reason, "harness not synced with its accounts");
        }
    }

    async fn take_requests(&mut self) {
        let pending = match self.daemon.query_ledger(pending_listings).await {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(%error, "model listing requests could not be read; they stay pending");
                return;
            }
        };
        for intent in pending {
            if !self.taken.insert(intent.intent_key.clone()) {
                continue;
            }
            match self.lanes.get_mut(&intent.harness_key) {
                Some(lane) => lane.waiting.push(intent),
                None => {
                    let key = &intent.harness_key;
                    let accounts = self.daemon.read(|state| discovery_accounts(state, key));
                    let reason = accounts.err().unwrap_or_else(|| {
                        "no installed provider can list the models of this harness".into()
                    });
                    self.refuse(vec![intent], &reason).await;
                }
            }
        }
    }

    async fn consider_all(&mut self) {
        for key in self.keys() {
            self.consider(&key).await;
        }
    }

    /// Starts a listing when one is due and none runs; without usable accounts it answers the waiting requests instead.
    async fn consider(&mut self, key: &str) {
        let accounts = self.daemon.read(|state| discovery_accounts(state, key));
        let Some(lane) = self.lanes.get_mut(key) else {
            return;
        };
        let accounts = match accounts {
            Ok(accounts) => accounts,
            Err(reason) => {
                (lane.listed, lane.failed) = (None, None);
                let waiting = std::mem::take(&mut lane.waiting);
                self.refuse(waiting, &reason).await;
                return;
            }
        };
        if lane.run.is_some() {
            return;
        }
        lane.failed.take_if(|failed| failed.accounts != accounts);
        let due = match &lane.failed {
            Some(failed) => failed.retry_at <= Instant::now(),
            None => lane.listed.as_ref() != Some(&accounts),
        };
        if !due && lane.waiting.is_empty() {
            return;
        }
        let Some(provider) = self.registry.by_harness(key).cloned() else {
            return;
        };
        let task = self.runs.spawn(list_models(
            self.daemon.clone(),
            provider,
            self.host.clone(),
            self.endpoints.clone(),
            accounts.clone(),
        ));
        lane.run = Some(Run {
            task: task.id(),
            accounts,
            intents: std::mem::take(&mut lane.waiting),
        });
    }

    async fn finish(&mut self, ended: Result<(Id, Result<ModelListing, String>), JoinError>) {
        let (task, outcome) = match ended {
            Ok(ended) => ended,
            Err(error) => {
                tracing::error!(%error, "a model listing stopped unexpectedly");
                let reason = "the model listing stopped unexpectedly".to_owned();
                (error.id(), Err(reason))
            }
        };
        let Some((key, run)) = self.lanes.iter_mut().find_map(|(key, lane)| {
            let run = lane.run.take_if(|run| run.task == task)?;
            Some((key.clone(), run))
        }) else {
            return;
        };
        let outcome = outcome.and_then(|listing| match listing.models.is_empty() {
            true => Err("the provider listed no models".to_owned()),
            false => Ok(listing),
        });
        let ended = match outcome {
            Ok(listing) => self.install(&key, &run, listing).await,
            Err(reason) => {
                let now = self.daemon.read(|state| discovery_accounts(state, &key));
                if now.as_ref() == Ok(&run.accounts) {
                    Ended::Failed(reason)
                } else {
                    Ended::Stale
                }
            }
        };
        self.record(&key, run, ended).await;
        self.consider(&key).await;
    }

    async fn install(&self, key: &str, run: &Run, listing: ModelListing) -> Ended {
        for reason in &listing.degraded {
            tracing::warn!(harness_key = key, %reason, "model listing degraded: it may miss models, so none is removed");
        }
        let (harness_key, accounts, intents) =
            (key.to_owned(), run.accounts.clone(), run.intents.clone());
        let installed = self
            .daemon
            .host(move |tx| {
                if discovery_accounts(tx.state(), &harness_key).as_ref() != Ok(&accounts) {
                    return Ok(false);
                }
                let complete = listing.degraded.is_empty();
                install_listing(tx, &harness_key, &listing.models, complete)?;
                for intent in &intents {
                    settle_listing(tx, intent, Ok(()))?;
                }
                Ok(true)
            })
            .await;
        match installed {
            Ok(Ok(true)) => Ended::Installed,
            Ok(Ok(false)) => Ended::Stale,
            other => {
                let error = refusal(other).unwrap_or_default();
                tracing::warn!(harness_key = key, %error, "a model listing was not stored");
                Ended::Failed("the model list could not be stored".into())
            }
        }
    }

    async fn record(&mut self, key: &str, run: Run, ended: Ended) {
        let Some(lane) = self.lanes.get_mut(key) else {
            return;
        };
        match ended {
            Ended::Installed => {
                (lane.listed, lane.failed) = (Some(run.accounts), None);
                self.release(&run.intents);
            }
            Ended::Stale => {
                tracing::info!(
                    harness_key = key,
                    "model listing dropped: its accounts changed while it ran"
                );
                lane.waiting.splice(0..0, run.intents);
            }
            Ended::Failed(reason) => {
                let earlier = lane
                    .failed
                    .take_if(|failed| failed.accounts == run.accounts);
                let attempts = earlier.map_or(1, |failed| failed.attempts.saturating_add(1));
                let retry_in = retry_delay(attempts);
                lane.failed = Some(FailedRun {
                    accounts: run.accounts,
                    attempts,
                    retry_at: Instant::now() + retry_in,
                });
                tracing::warn!(
                    harness_key = key,
                    %reason,
                    attempts,
                    retry_in_secs = retry_in.as_secs(),
                    "model discovery failed; the models listed before stay"
                );
                self.refuse(run.intents, &reason).await;
            }
        }
    }

    async fn refuse(&mut self, intents: Vec<ListingIntent>, reason: &str) {
        if intents.is_empty() {
            return;
        }
        let cut = reason.floor_char_boundary(MAX_REASON_BYTES);
        let (asked, reason) = (intents.clone(), reason[..cut].to_owned());
        let settled = self
            .daemon
            .host(move |tx| {
                asked
                    .iter()
                    .try_for_each(|intent| settle_listing(tx, intent, Err(&reason)))
            })
            .await;
        if let Some(error) = refusal(settled) {
            tracing::warn!(%error, "model listing requests could not be answered; they stay pending");
        }
        self.release(&intents);
    }

    fn release(&mut self, intents: &[ListingIntent]) {
        for intent in intents {
            self.taken.remove(&intent.intent_key);
        }
    }
}

fn accepts_a_listing(receipt: &v1::Receipt) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Accepted as i32)
        && receipt
            .result
            .as_ref()
            .is_some_and(|result| result.kind == v1::Harness::KIND)
}

fn refusal<T>(outcome: Result<Result<T, crate::error::Rejection>, Status>) -> Option<String> {
    match outcome {
        Ok(Ok(_)) => None,
        Ok(Err(rejection)) => Some(format!("{rejection:?}")),
        Err(status) => Some(status.message().to_owned()),
    }
}

fn retry_delay(attempts: u32) -> Duration {
    let doublings = attempts.saturating_sub(1).min(10);
    (RETRY_FIRST * (1 << doublings)).min(RETRY_CAP)
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
