//! The one owner of the harness catalogue: registers it at boot, follows account commits, and runs model listings.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::provider_catalog::AccountModels;
use akort_daemon_mission::harness::catalog_sync::{
    AccountSet, Listing, ListingIntent, UNREADABLE_LISTING, accounts_fingerprint,
    discovery_accounts, install_listing, needs_sync, pending_listings, settle_listing,
    sync_catalog, sync_harness,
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
use listing::{list_models, shorten};

const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_CAP: Duration = Duration::from_secs(600);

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
        unsettled: Vec::new(),
        seen: None,
        repair_at: None,
        repairs: 0,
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
    /// `retry` when an account did not answer.
    Installed {
        retry: bool,
    },
    /// The accounts changed while it ran, so it answers nobody.
    Stale,
    Failed(String),
    /// The ledger refused the outcome, so its requests are still open.
    Unstored(String),
}

struct Service {
    daemon: Arc<AkortDaemon>,
    registry: Arc<ProviderRegistry>,
    host: Arc<dyn ProcessHost>,
    endpoints: Arc<dyn EndpointSource>,
    lanes: BTreeMap<String, Lane>,
    /// Intent keys of the requests this service holds until their settlement commits.
    taken: BTreeSet<String>,
    /// Requests whose refusal the ledger did not take yet, with the reason.
    unsettled: Vec<(Vec<ListingIntent>, String)>,
    /// The accounts as the last commit left them.
    seen: Option<u64>,
    /// When to go over the ledger again after it failed.
    repair_at: Option<Instant>,
    repairs: u32,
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
                () = sleep_until(self.repair_at) => self.repair().await,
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
        self.seen = Some(self.daemon.read(accounts_fingerprint));
        for key in self.keys() {
            self.sync(&key).await;
        }
        self.take_requests().await;
        self.consider_all().await;
    }

    /// Not every commit that moves an account carries an event of that account, so each one is compared.
    async fn follow(&mut self, batch: &CommitBatch) {
        let accounts = Some(self.daemon.read(accounts_fingerprint));
        let moved = self.seen != accounts;
        self.seen = accounts;
        if moved {
            for key in self.keys() {
                self.sync(&key).await;
            }
        }
        let asked = batch.events.iter().any(|(_, event, _)| {
            matches!(&event.change, Some(Change::Receipt(receipt)) if accepts_a_listing(receipt))
        });
        if asked {
            self.take_requests().await;
        }
        if moved || asked {
            self.consider_all().await;
        }
    }

    /// Goes over everything the ledger refused before; a new refusal plans the next, later round.
    async fn repair(&mut self) {
        self.repair_at = None;
        for (intents, reason) in std::mem::take(&mut self.unsettled) {
            self.refuse(intents, reason).await;
        }
        self.resync().await;
        if self.repair_at.is_none() {
            self.repairs = 0;
        }
    }

    fn plan_repair(&mut self) {
        if self.repair_at.is_none() {
            self.repairs = self.repairs.saturating_add(1);
            self.repair_at = Some(Instant::now() + retry_delay(self.repairs));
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

    async fn sync(&mut self, key: &str) {
        let env = self.daemon.environment_id();
        if !self.daemon.read(|state| needs_sync(state, env, key)) {
            return;
        }
        let harness_key = key.to_owned();
        let synced = self
            .daemon
            .host(move |tx| sync_harness(tx, &harness_key))
            .await;
        if let Some(reason) = refusal(synced) {
            tracing::warn!(harness_key = key, %reason, "harness not synced with its accounts; trying again later");
            self.plan_repair();
        }
    }

    async fn take_requests(&mut self) {
        let pending = match self.daemon.query_ledger(pending_listings).await {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(%error, "model listing requests could not be read; trying again later");
                self.plan_repair();
                return;
            }
        };
        for intent in pending {
            if !self.taken.insert(intent.intent_key.clone()) {
                continue;
            }
            let Some(key) = intent.harness().map(str::to_owned) else {
                self.refuse(vec![intent], UNREADABLE_LISTING.into()).await;
                continue;
            };
            match self.lanes.get_mut(&key) {
                Some(lane) => lane.waiting.push(intent),
                None => {
                    let accounts = self.daemon.read(|state| discovery_accounts(state, &key));
                    let reason = accounts.err().unwrap_or_else(|| {
                        "no installed provider can list the models of this harness".into()
                    });
                    self.refuse(vec![intent], reason).await;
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
                self.refuse(waiting, reason).await;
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
        let ended = self.conclude(&key, &run, outcome).await;
        self.record(&key, run, ended).await;
        self.consider(&key).await;
    }

    /// Stores the outcome and answers its requests in one transaction, unless the accounts are no longer the listed ones.
    async fn conclude(&self, key: &str, run: &Run, outcome: Result<ModelListing, String>) -> Ended {
        let outcome = outcome.and_then(|listing| match listing.models.is_empty() {
            true => Err("the provider listed no models".to_owned()),
            false => Ok(listing),
        });
        for reason in outcome.iter().flat_map(|listing| &listing.degraded) {
            tracing::warn!(harness_key = key, %reason, "model listing degraded: it may miss models");
        }
        let unstored = match &outcome {
            Ok(_) => "the model list could not be stored".to_owned(),
            Err(reason) => reason.clone(),
        };
        let (harness_key, accounts, intents) =
            (key.to_owned(), run.accounts.clone(), run.intents.clone());
        let stored = self
            .daemon
            .host(move |tx| {
                if discovery_accounts(tx.state(), &harness_key).as_ref() != Ok(&accounts) {
                    return Ok(Ended::Stale);
                }
                let (answer, ended) = match outcome {
                    Ok(listing) => {
                        let ModelListing {
                            models,
                            degraded,
                            accounts,
                        } = &listing;
                        let listed = Listing {
                            models,
                            accounts: accounts.as_ref(),
                            complete: degraded.is_empty(),
                        };
                        install_listing(tx, &harness_key, &listed)?;
                        let mut answers = accounts.iter().flat_map(BTreeMap::values);
                        let retry = answers.any(|answer| *answer == AccountModels::Failed);
                        (None, Ended::Installed { retry })
                    }
                    Err(reason) => (Some(shorten(&reason).to_owned()), Ended::Failed(reason)),
                };
                for intent in &intents {
                    settle_listing(tx, intent, answer.as_deref().map_or(Ok(()), Err))?;
                }
                Ok(ended)
            })
            .await;
        match stored {
            Ok(Ok(ended)) => ended,
            other => {
                let error = refusal(other).unwrap_or_default();
                tracing::warn!(harness_key = key, %error, "the outcome of a model listing was not stored");
                Ended::Unstored(unstored)
            }
        }
    }

    async fn record(&mut self, key: &str, run: Run, ended: Ended) {
        let Some(lane) = self.lanes.get_mut(key) else {
            return;
        };
        let reason = match &ended {
            Ended::Stale => {
                tracing::info!(
                    harness_key = key,
                    "model listing dropped: its accounts changed while it ran"
                );
                lane.waiting.splice(0..0, run.intents);
                return;
            }
            Ended::Installed { retry } => {
                lane.listed = Some(run.accounts.clone());
                retry.then_some("an account did not answer")
            }
            Ended::Failed(reason) | Ended::Unstored(reason) => Some(reason.as_str()),
        };
        let earlier = lane
            .failed
            .take()
            .filter(|failed| failed.accounts == run.accounts);
        if let Some(reason) = reason {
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
                "model discovery incomplete; the models listed before stay"
            );
        }
        match ended {
            Ended::Unstored(reason) => self.refuse(run.intents, reason).await,
            _ => self.release(&run.intents),
        }
    }

    /// Answers the requests with the reason; the service keeps those the ledger does not take and tries again.
    async fn refuse(&mut self, intents: Vec<ListingIntent>, reason: String) {
        if intents.is_empty() {
            return;
        }
        let (asked, answer) = (intents.clone(), shorten(&reason).to_owned());
        let settled = self
            .daemon
            .host(move |tx| {
                asked
                    .iter()
                    .try_for_each(|intent| settle_listing(tx, intent, Err(&answer)))
            })
            .await;
        match refusal(settled) {
            None => self.release(&intents),
            Some(error) => {
                tracing::warn!(%error, "model listing requests could not be answered; trying again later");
                self.unsettled.push((intents, reason));
                self.plan_repair();
            }
        }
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
