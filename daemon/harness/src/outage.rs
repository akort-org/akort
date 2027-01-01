//! Provider outages: [`HealthBridge`] routes an attempt's terminal through the outage close, and the
//! [`Supervisor`] proves each held account's recovery (reachability or its persisted timer) and resumes it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use akort_proto::v1::{self, AccountLifecycleStatus};
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::pool::{ProbeOutcome, ProbeTarget, RuntimeAdapter, TurnAttempt, TurnObserver};
use super::settle::TurnLedger;
use super::{ProviderSignal, classify};
use crate::Io;
use crate::clock::from_ts;
use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::mcp::advisories::{CommandSample, UsageSample};
pub use crate::providers::core::probe::{
    PROBE_TIMEOUT, models_uri, probe_base, probe_fixed_base, proves_path,
};
use crate::providers::types::descriptor::rejects_credential;
use crate::routing::accounts;
use crate::scheduler::{self, OutageHold, ProofClass, Recovery};
use crate::state::{AccountEndpoint, DaemonState, account_status};

/// Accounts probed at once.
pub const PROBE_CONCURRENCY: usize = 8;
/// How often the supervisor recomputes its due set.
pub const SUPERVISOR_TICK: Duration = Duration::from_secs(1);
/// Reason recorded on a held agent whose account has nothing to probe.
pub const NO_PROBE: &str = "no_probe";
/// Reason recorded on a held agent whose account's probe did not prove the path.
pub const PROBE_UNREACHABLE: &str = "probe_unreachable";

/// Records outage-class provider signals on the attempt's ledger entry so its terminal runs the outage close.
pub struct HealthBridge {
    ledger: Arc<TurnLedger>,
}

impl HealthBridge {
    /// Installs [`scheduler::outage_terminal_in_tx`] as the ledger's outage close.
    pub fn new(ledger: Arc<TurnLedger>) -> Self {
        ledger.set_outage_terminal(Arc::new(scheduler::outage_terminal_in_tx));
        Self { ledger }
    }
}

/// `signal` with the login its turn was dispatched under, so a late 401 never marks a newer one.
pub(crate) fn of_dispatched_login(
    ledger: &TurnLedger,
    intent_key: &str,
    signal: ProviderSignal,
) -> ProviderSignal {
    let credential_epoch = ledger
        .dispatched_governance(intent_key)
        .and_then(|governance| governance.credential_epoch);
    if credential_epoch.is_none() && rejects_credential(&signal) {
        tracing::warn!(
            code = "rejected_login_epoch_unknown",
            %intent_key,
            "no login is recorded for this turn; its rejection counts against the account's current one, unless the turn can no longer be verified"
        );
    }
    ProviderSignal {
        credential_epoch,
        ..signal
    }
}

impl TurnObserver for HealthBridge {
    fn on_usage<'a>(&'a self, _agent_id: &'a str, _sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_file_edit<'a>(
        &'a self,
        _agent_id: &'a str,
        _path: &'a str,
        _changed_loc: u64,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _agent_id: &'a str, _sample: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_provider_error<'a>(
        &'a self,
        agent_id: &'a str,
        attempt: &'a TurnAttempt,
        signal: ProviderSignal,
    ) -> Io<'a, ()> {
        // Session loss and other fatal config settle normally; an outage takes a hold, a rejected login marks its account.
        if ProofClass::of(classify(&signal)).is_some() || rejects_credential(&signal) {
            let signal = of_dispatched_login(&self.ledger, &attempt.intent_key, signal);
            self.ledger
                .record_provider_signal(agent_id, attempt, signal);
        }
        Box::pin(async {})
    }
}

/// One account the supervisor owes a proof, its endpoint and epoch read in one snapshot; the adapter proves that endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueAccount {
    pub account: String,
    pub harness_key: String,
    pub endpoint: Option<AccountEndpoint>,
    pub epoch: u64,
    /// A network-class hold whose deadline and backoff passed: probe now.
    pub probe: bool,
    /// A timer-class hold or the account's cooldown elapsed: recover on the timer.
    pub timer: bool,
}

/// When the agent's re-armed probe backoff lets the next probe run; an agent without an overlay is due now.
fn backoff_at(state: &DaemonState, agent_id: &str) -> Option<i64> {
    state
        .get::<v1::Agent>(agent_id)
        .and_then(|agent| agent.overlay.as_ref())
        .and_then(|overlay| overlay.next_probe_at.as_ref())
        .and_then(from_ts)
        .map(|at| at.timestamp_millis())
}

/// Every account with a durable outage hold, plus accounts in cooldown; overlays only pace probes, never hide a hold.
pub fn due_set(state: &DaemonState, now_ms: i64) -> Vec<DueAccount> {
    let mut accounts: BTreeMap<String, Vec<OutageHold>> = BTreeMap::new();
    for hold in scheduler::outage_holds(state) {
        accounts.entry(hold.account.clone()).or_default().push(hold);
    }
    for (key, account) in &state.tables.accounts {
        if account_status(account) == Some(AccountLifecycleStatus::AccountStatusCooldown) {
            accounts.entry(key.clone()).or_default();
        }
    }
    accounts
        .into_iter()
        .map(|(account, holds)| {
            let row = state.get::<v1::Account>(&account);
            let cooldown_elapsed = row.is_some_and(|row| {
                account_status(row) == Some(AccountLifecycleStatus::AccountStatusCooldown)
                    && row
                        .resets_at
                        .as_ref()
                        .and_then(from_ts)
                        .is_none_or(|at| at.timestamp_millis() <= now_ms)
            });
            let elapsed = |proof| {
                holds
                    .iter()
                    .filter(move |hold| hold.proof == proof && hold.elapsed(now_ms))
            };
            let probe = elapsed(ProofClass::Network)
                .any(|hold| backoff_at(state, &hold.agent_id).is_none_or(|at| at <= now_ms));
            let timer = cooldown_elapsed || elapsed(ProofClass::Timer).next().is_some();
            let meta = state.internal.accounts.get(&account);
            DueAccount {
                harness_key: row.map(|row| row.harness_key.clone()).unwrap_or_default(),
                endpoint: meta.and_then(|meta| meta.endpoint.clone()),
                epoch: meta.map_or(0, |meta| meta.probe_epoch),
                probe,
                timer,
                account,
            }
        })
        .collect()
}

/// What one supervisor round did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RoundReport {
    pub probed: Vec<(String, ProbeOutcome)>,
    pub resumed: Vec<String>,
    /// Accounts whose proof was discarded: a hold was recorded after its epoch was read, or their source went away.
    pub stale: Vec<String>,
}

/// Proves held accounts' recovery and resumes their agents; host liveness never counts as proof.
pub struct Supervisor {
    daemon: Arc<AkortDaemon>,
    /// Keyed by harness key; each probes through its own transport, so a route endpoint keeps its TLS and URL policy.
    adapters: BTreeMap<String, Arc<dyn RuntimeAdapter>>,
    /// Due accounts already reported to have no source; each is logged once until it has one or is no longer due.
    sourceless: Mutex<BTreeSet<String>>,
}

impl Supervisor {
    pub fn new(
        daemon: Arc<AkortDaemon>,
        adapters: BTreeMap<String, Arc<dyn RuntimeAdapter>>,
    ) -> Self {
        Self {
            daemon,
            adapters,
            sourceless: Mutex::default(),
        }
    }

    /// Runs [`Self::round`] every [`SUPERVISOR_TICK`] until the handle is aborted.
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SUPERVISOR_TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                self.round().await;
            }
        })
    }

    /// Keeps the accounts whose source is on; the write that applies a proof checks it again.
    async fn with_enabled_source(&self, due: Vec<DueAccount>) -> Vec<DueAccount> {
        if due.is_empty() {
            self.sourceless.lock().clear();
            return due;
        }
        let looked_up = crate::internal::read_sql(&self.daemon, move |sql| {
            due.into_iter()
                .map(|account| match accounts::get(sql, &account.account) {
                    Ok(source) => Ok((account, source.map(|source| source.enabled))),
                    Err(error) => Err(DaemonError::Invalid(error.to_string())),
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .await;
        let looked_up = match looked_up {
            Ok(looked_up) => looked_up,
            Err(error) => {
                tracing::error!(%error, "account sources unreadable; no account is probed or recovered");
                return Vec::new();
            }
        };
        let mut usable = Vec::new();
        let mut missing = BTreeSet::new();
        for (account, enabled) in looked_up {
            match enabled {
                Some(true) => usable.push(account),
                Some(false) => {
                    tracing::debug!(account_id = %account.account, "a turned off account keeps its hold")
                }
                None => {
                    missing.insert(account.account);
                }
            }
        }
        let mut reported = self.sourceless.lock();
        for account_id in missing.difference(&reported) {
            tracing::error!(
                code = "account_without_source",
                %account_id,
                "a held account has no account source; it is neither probed nor recovered"
            );
        }
        *reported = missing;
        usable
    }

    pub async fn round(&self) -> RoundReport {
        let now_ms = self.daemon.now().timestamp_millis();
        let mut due = self.daemon.read(|state| due_set(state, now_ms));
        due.retain(|account| account.timer || account.probe);
        let due = self.with_enabled_source(due).await;
        let mut report = RoundReport::default();
        for account in due.iter().filter(|account| account.timer) {
            self.recover(&mut report, account, ProofClass::Timer).await;
        }
        let gate = Arc::new(Semaphore::new(PROBE_CONCURRENCY));
        let mut probes = JoinSet::new();
        for account in due.into_iter().filter(|account| account.probe) {
            let adapter = self.adapters.get(&account.harness_key).cloned();
            let gate = gate.clone();
            probes.spawn(async move {
                let _permit = gate.acquire_owned().await;
                let target = ProbeTarget {
                    account_key: account.account.clone(),
                    endpoint: account.endpoint.clone(),
                    epoch: account.epoch,
                };
                let outcome = match adapter {
                    Some(adapter) => tokio::time::timeout(PROBE_TIMEOUT, adapter.probe(&target))
                        .await
                        .unwrap_or(ProbeOutcome::Unreachable),
                    None => ProbeOutcome::Unsupported,
                };
                (account, outcome)
            });
        }
        while let Some(joined) = probes.join_next().await {
            let Ok((account, outcome)) = joined else {
                continue;
            };
            report.probed.push((account.account.clone(), outcome));
            let reason = match outcome {
                ProbeOutcome::Reachable => {
                    self.recover(&mut report, &account, ProofClass::Network)
                        .await;
                    continue;
                }
                ProbeOutcome::Unreachable => PROBE_UNREACHABLE,
                ProbeOutcome::Unsupported => NO_PROBE,
            };
            let (key, epoch) = (account.account.clone(), account.epoch);
            match self
                .daemon
                .host(move |tx| scheduler::probe_failed_in_tx(tx, &key, epoch, reason))
                .await
            {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => report.stale.push(account.account),
                Ok(Err(error)) => {
                    tracing::warn!(account = account.account, ?error, "probe backoff refused")
                }
                Err(error) => {
                    tracing::warn!(account = account.account, %error, "probe backoff not written")
                }
            }
        }
        report
    }

    async fn recover(&self, report: &mut RoundReport, account: &DueAccount, proof: ProofClass) {
        let (key, epoch) = (account.account.clone(), account.epoch);
        match self
            .daemon
            .host(move |tx| scheduler::recover_account_in_tx(tx, &key, proof, epoch))
            .await
        {
            Ok(Ok(Recovery::Applied { resumed, .. })) => report.resumed.extend(resumed),
            Ok(Ok(Recovery::Stale)) => report.stale.push(account.account.clone()),
            Ok(Err(error)) => tracing::warn!(account = account.account, ?error, "recovery refused"),
            Err(error) => tracing::warn!(account = account.account, %error, "recovery not written"),
        }
    }
}

#[cfg(test)]
mod login_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain_tests::outage::{
        OutageRig, SourceChange, attempt_of, network_signal, quota_signal, rate_signal,
    };
    use crate::pool::TurnOutcome;
    use crate::pool::{FakeAdapter, FakeCall, RuntimeClass};
    use crate::settle::Settled;

    fn supervisor(rig: &OutageRig, fake: Option<Arc<FakeAdapter>>) -> Supervisor {
        let harness = rig.account_row().harness_key;
        let adapters = fake
            .into_iter()
            .map(|fake| (harness.clone(), fake as Arc<dyn RuntimeAdapter>))
            .collect();
        Supervisor::new(rig.daemon.clone(), adapters)
    }

    fn probes(fake: &FakeAdapter) -> usize {
        fake.calls()
            .iter()
            .filter(|call| matches!(call, FakeCall::Probe(_)))
            .count()
    }

    fn due(rig: &OutageRig) -> Option<DueAccount> {
        let now = rig.daemon.now().timestamp_millis();
        rig.daemon
            .read(|state| due_set(state, now))
            .into_iter()
            .find(|due| due.account == rig.account)
    }

    fn reason(rig: &OutageRig, agent: &str) -> String {
        rig.agent(agent)
            .overlay
            .and_then(|overlay| overlay.error)
            .map(|error| error.reason_code)
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn health_bridge_routes_only_outage_terminals_through_the_close() {
        let rig = OutageRig::new("outage-health-bridge", 2).await;
        let (outage, lost) = (rig.agents[0].clone(), rig.agents[1].clone());
        let ledger = Arc::new(TurnLedger::manual(rig.daemon.clone()));
        let bridge = HealthBridge::new(ledger.clone());
        let session_lost = ProviderSignal {
            session_missing: true,
            ..Default::default()
        };
        for (agent, signal) in [(&outage, network_signal()), (&lost, session_lost)] {
            let attempt = attempt_of(agent);
            let pin = rig
                .daemon
                .read(|s| s.tables.pins[agent.as_str()].generation);
            ledger.expect(agent, &attempt, pin);
            ledger.started(&attempt.intent_key).await;
            bridge.on_provider_error(agent, &attempt, signal).await;
            ledger.settled(agent, &attempt, TurnOutcome::Failed("provider".into()));
        }
        let terminals: BTreeMap<String, Settled> =
            ledger.tick().await.terminals.into_iter().collect();
        assert_eq!(
            terminals,
            BTreeMap::from([
                (attempt_of(&outage).intent_key, Settled::OutageClosed),
                (attempt_of(&lost).intent_key, Settled::Settled),
            ])
        );
        assert!(rig.meta(&outage).hold.is_some());
        assert!(rig.meta(&lost).hold.is_none());
    }

    #[tokio::test]
    async fn probe_failure_backs_off() {
        let rig = OutageRig::new("outage-probe-backoff", 1).await;
        let agent = rig.agents[0].clone();
        rig.close(&agent, network_signal()).await.expect("close");
        let fake = Arc::new(FakeAdapter::new("fake", RuntimeClass::PerSessionSubprocess));
        fake.script_probe(ProbeOutcome::Unreachable);
        let supervisor = supervisor(&rig, Some(fake.clone()));
        assert!(
            supervisor.round().await.probed.is_empty(),
            "the close's own backoff paces the first probe"
        );
        rig.clock.advance(chrono::Duration::seconds(3));
        let report = supervisor.round().await;
        assert_eq!(
            report.probed,
            vec![(rig.account.clone(), ProbeOutcome::Unreachable)]
        );
        assert_eq!(reason(&rig, &agent), PROBE_UNREACHABLE);
        rig.clock.advance(chrono::Duration::seconds(1));
        supervisor.round().await;
        assert_eq!(probes(&fake), 1, "a failed probe re-arms the backoff");
        rig.clock.advance(chrono::Duration::seconds(4));
        fake.script_probe(ProbeOutcome::Reachable);
        let report = supervisor.round().await;
        assert_eq!(probes(&fake), 2);
        assert_eq!(report.resumed, vec![agent.clone()]);
        assert!(rig.meta(&agent).hold.is_none());
    }

    #[tokio::test]
    async fn quota_hold_waits_for_reset_not_probe() {
        let rig = OutageRig::new("outage-quota-supervisor", 1).await;
        rig.disable_other_sources().await;
        let agent = rig.agents[0].clone();
        let reset = rig.daemon.now() + chrono::Duration::hours(1);
        rig.close(&agent, quota_signal(reset)).await.expect("close");
        let fake = Arc::new(FakeAdapter::new("fake", RuntimeClass::PerSessionSubprocess));
        fake.script_probe(ProbeOutcome::Reachable);
        let supervisor = supervisor(&rig, Some(fake.clone()));
        rig.clock.advance(chrono::Duration::minutes(5));
        assert!(supervisor.round().await.resumed.is_empty());
        assert!(rig.meta(&agent).hold.is_some());
        rig.clock.set(reset);
        assert_eq!(supervisor.round().await.resumed, vec![agent.clone()]);
        assert_eq!(
            probes(&fake),
            0,
            "only the persisted timer proves a quota hold"
        );
    }

    #[tokio::test]
    async fn an_account_without_a_source_that_is_on_is_neither_probed_nor_recovered() {
        for change in [SourceChange::Delete, SourceChange::TurnOff] {
            let rig = OutageRig::new("outage-sourceless", 2).await;
            let (net, rate) = (rig.agents[0].clone(), rig.agents[1].clone());
            rig.close(&net, network_signal()).await.expect("close");
            rig.close(&rate, rate_signal(30_000)).await.expect("close");
            rig.change_source(change).await;
            let fake = Arc::new(FakeAdapter::new("fake", RuntimeClass::PerSessionSubprocess));
            fake.script_probe(ProbeOutcome::Reachable);
            let supervisor = supervisor(&rig, Some(fake.clone()));
            for _ in 0..2 {
                rig.clock.advance(chrono::Duration::seconds(31));
                let due = due(&rig).expect("held");
                assert!(due.probe && due.timer, "{change:?}: {due:?}");
                assert_eq!(supervisor.round().await, RoundReport::default());
            }
            assert_eq!(probes(&fake), 0, "{change:?}");
            for agent in [&net, &rate] {
                assert!(rig.meta(agent).hold.is_some(), "{change:?}");
                assert!(rig.agent(agent).overlay.is_some(), "{change:?}");
                assert_eq!(rig.resume_wakes(agent), 0, "{change:?}");
            }
            let reported = supervisor.sourceless.lock().contains(&rig.account);
            assert_eq!(reported, change == SourceChange::Delete);
            if change == SourceChange::TurnOff {
                rig.change_source(SourceChange::TurnOn).await;
                let resumed = supervisor.round().await.resumed;
                assert_eq!(resumed, [rate.clone(), net.clone()], "timer, then probe");
                assert_eq!(probes(&fake), 1);
            }
        }
    }

    #[tokio::test]
    async fn a_source_that_goes_away_during_the_probe_discards_its_result() {
        use crate::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};
        for change in [SourceChange::Delete, SourceChange::TurnOff] {
            for (status, outcome) in [
                ("200 OK", ProbeOutcome::Reachable),
                ("503 Service Unavailable", ProbeOutcome::Unreachable),
            ] {
                let rig = Arc::new(OutageRig::new("outage-source-race", 1).await);
                let agent = rig.agents[0].clone();
                rig.close(&agent, network_signal()).await.expect("close");
                let changed = rig.clone();
                let url = serve_after(status, move || {
                    let rig = changed.clone();
                    async move { rig.change_source(change).await }
                })
                .await;
                rig.set_endpoint(&url).await;
                rig.clock.advance(chrono::Duration::seconds(3));
                let before = (rig.agent(&agent), rig.account_row());
                let adapter: Arc<dyn RuntimeAdapter> =
                    Arc::new(LocalOpenAiV1::new(LocalV1Config::default()));
                let adapters = BTreeMap::from([(rig.account_row().harness_key, adapter)]);
                let supervisor = Supervisor::new(rig.daemon.clone(), adapters);
                let report = supervisor.round().await;
                let expected = RoundReport {
                    probed: vec![(rig.account.clone(), outcome)],
                    stale: vec![rig.account.clone()],
                    ..Default::default()
                };
                assert_eq!(report, expected, "{change:?} {status}");
                assert_eq!((rig.agent(&agent), rig.account_row()), before);
                assert!(rig.meta(&agent).hold.is_some(), "{change:?} {status}");
                assert_eq!(rig.resume_wakes(&agent), 0, "{change:?} {status}");
            }
        }
    }

    #[tokio::test]
    async fn network_only_hold_tracked_without_cooldown() {
        let rig = OutageRig::new("outage-network-only", 1).await;
        let agent = rig.agents[0].clone();
        rig.close(&agent, network_signal()).await.expect("close");
        let id = agent.clone();
        rig.daemon
            .host(move |tx| {
                let mut row = tx.get::<v1::Agent>(&id).cloned().expect("agent");
                row.overlay = None;
                tx.put(row);
                Ok(())
            })
            .await
            .expect("host")
            .expect("drop overlay");
        assert_ne!(
            account_status(&rig.account_row()),
            Some(AccountLifecycleStatus::AccountStatusCooldown)
        );
        let due = due(&rig).expect("a durable hold is due without an overlay or cooldown");
        assert!(due.probe && !due.timer, "{due:?}");
    }

    #[tokio::test]
    async fn cooldown_tracked_after_rollover() {
        let rig = OutageRig::new("outage-cooldown-rollover", 1).await;
        let agent = rig.agents[0].clone();
        let reset = rig.daemon.now() + chrono::Duration::hours(1);
        rig.close(&agent, quota_signal(reset)).await.expect("close");
        let id = agent.clone();
        rig.daemon
            .host(move |tx| crate::scheduler::rollover(tx, &id, None, "test"))
            .await
            .expect("host")
            .expect("rollover");
        let moved = rig
            .daemon
            .read(|s| s.tables.pins[agent.as_str()].account_key.clone());
        assert_ne!(
            moved, rig.account,
            "the agent rolled over off the cooled account"
        );
        let id = agent.clone();
        rig.daemon
            .host(move |tx| {
                let mut row = tx.get::<v1::Agent>(&id).cloned().expect("agent");
                row.overlay = None;
                tx.put(row);
                Ok(())
            })
            .await
            .expect("host")
            .expect("drop overlay");
        let due_now =
            due(&rig).expect("the held agent keeps its cooled account due after rollover");
        assert!(!due_now.timer && !due_now.probe, "{due_now:?}");
        let id = agent.clone();
        rig.daemon
            .host(move |tx| {
                tx.internal().agents.get_mut(&id).expect("meta").hold = None;
                Ok(())
            })
            .await
            .expect("host")
            .expect("owner resume");
        assert!(
            due(&rig).is_some(),
            "a cooled account is due without any hold"
        );
        rig.clock.set(reset);
        assert!(due(&rig).is_some_and(|due| due.timer));
        supervisor(&rig, None).round().await;
        assert_eq!(
            account_status(&rig.account_row()),
            Some(AccountLifecycleStatus::AccountStatusActive)
        );
    }

    #[tokio::test]
    async fn route_endpoint_is_probed_through_its_adapter() {
        let rig = OutageRig::new("outage-endpoint-adapter", 1).await;
        let agent = rig.agents[0].clone();
        rig.close(&agent, network_signal()).await.expect("close");
        rig.set_endpoint("http://192.0.2.1").await;
        assert_eq!(
            models_uri("http://192.0.2.1"),
            None,
            "cleartext only on loopback"
        );
        let fake = Arc::new(FakeAdapter::new("fake", RuntimeClass::PerSessionSubprocess));
        fake.script_probe(ProbeOutcome::Reachable);
        rig.clock.advance(chrono::Duration::seconds(3));
        let report = supervisor(&rig, Some(fake.clone())).round().await;
        let epoch = rig.epoch();
        let targets: Vec<ProbeTarget> = fake
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                FakeCall::Probe(target) => Some(target),
                _ => None,
            })
            .collect();
        assert_eq!(
            targets,
            vec![ProbeTarget {
                account_key: rig.account.clone(),
                endpoint: Some(AccountEndpoint {
                    url: "http://192.0.2.1".into(),
                    secret: None,
                }),
                epoch,
            }],
            "the adapter is asked to prove the snapshot's endpoint at its epoch"
        );
        assert_eq!(report.resumed, vec![agent.clone()]);
    }

    fn target(endpoint: Option<&str>) -> ProbeTarget {
        ProbeTarget {
            account_key: "acct".into(),
            endpoint: endpoint.map(|url| AccountEndpoint {
                url: url.into(),
                secret: None,
            }),
            epoch: 7,
        }
    }

    #[tokio::test]
    async fn a_fixed_public_base_never_proves_a_configured_endpoint() {
        let healthy = serve_status("200 OK").await;
        assert_eq!(
            probe_fixed_base(&target(None), &healthy).await,
            ProbeOutcome::Reachable
        );
        assert_eq!(
            probe_fixed_base(&target(Some("https://route.invalid")), &healthy).await,
            ProbeOutcome::Unsupported,
            "a healthy public API says nothing about the account's own route"
        );
    }

    #[tokio::test]
    async fn local_v1_proves_the_snapshot_endpoint_under_its_policy() {
        use crate::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};
        let adapter = LocalOpenAiV1::new(LocalV1Config::default());
        let up = serve_status("401 Unauthorized").await;
        assert_eq!(
            adapter.probe(&target(Some(&up))).await,
            ProbeOutcome::Reachable
        );
        let down = serve_status("503 Service Unavailable").await;
        assert_eq!(
            adapter.probe(&target(Some(&down))).await,
            ProbeOutcome::Unreachable
        );
        assert_eq!(
            adapter.probe(&target(Some("http://192.0.2.1"))).await,
            ProbeOutcome::Unsupported,
            "cleartext off loopback is refused, never probed"
        );
    }

    fn bad_retry_after(status: u16) -> ProviderSignal {
        ProviderSignal {
            http_status: Some(status),
            retry_after_ms: Some(u64::MAX),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn outage_with_bad_retry_after_resumes_on_a_fresh_probe() {
        let rig = OutageRig::new("outage-503-bad-retry", 1).await;
        let agent = rig.agents[0].clone();
        rig.close(&agent, bad_retry_after(503))
            .await
            .expect("close");
        let fake = Arc::new(FakeAdapter::new("fake", RuntimeClass::PerSessionSubprocess));
        fake.script_probe(ProbeOutcome::Reachable);
        rig.clock.advance(chrono::Duration::seconds(3));
        let report = supervisor(&rig, Some(fake.clone())).round().await;
        assert_eq!(probes(&fake), 1);
        assert_eq!(
            report.resumed,
            vec![agent],
            "a network hold ignores a malformed wait"
        );
    }

    #[tokio::test]
    async fn rate_limit_with_bad_retry_after_waits_for_the_owner() {
        let rig = OutageRig::new("outage-429-bad-retry", 1).await;
        let agent = rig.agents[0].clone();
        rig.close(&agent, bad_retry_after(429))
            .await
            .expect("close");
        let fake = Arc::new(FakeAdapter::new("fake", RuntimeClass::PerSessionSubprocess));
        fake.script_probe(ProbeOutcome::Reachable);
        let supervisor = supervisor(&rig, Some(fake.clone()));
        rig.clock.advance(chrono::Duration::days(30));
        assert!(supervisor.round().await.resumed.is_empty());
        assert!(
            rig.meta(&agent).hold.is_some(),
            "unusable timer evidence is Owner-only"
        );
        assert_eq!(probes(&fake), 0, "a probe never proves a timer hold");
    }

    #[tokio::test]
    async fn no_probe_stays_held() {
        let rig = OutageRig::new("outage-no-probe", 1).await;
        let agent = rig.agents[0].clone();
        rig.close(&agent, network_signal()).await.expect("close");
        rig.clock.advance(chrono::Duration::seconds(3));
        let report = supervisor(&rig, None).round().await;
        assert_eq!(
            report.probed,
            vec![(rig.account.clone(), ProbeOutcome::Unsupported)]
        );
        assert!(report.resumed.is_empty());
        assert!(rig.meta(&agent).hold.is_some());
        assert_eq!(reason(&rig, &agent), NO_PROBE);
    }

    async fn serve_status(status: &'static str) -> String {
        serve_after(status, || async {}).await
    }

    /// Serves `status`, running `before` once each request is read and before it is answered.
    async fn serve_after<F: Future<Output = ()> + Send + 'static>(
        status: &'static str,
        before: impl Fn() -> F + Send + 'static,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf).await;
                before().await;
                let reply =
                    format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn wire_429_with_oversized_retry_after_waits_for_the_owner() {
        use crate::adapters::local_v1::{LocalOpenAiV1, LocalV1Config};
        use crate::pool::{
            LaunchSpec, PoolError, Prepared, SessionBinding, SessionKey, TurnRequest,
        };
        let rig = OutageRig::new("outage-wire-429-overflow", 1).await;
        let agent = &rig.agents[0];
        let adapter = LocalOpenAiV1::new(LocalV1Config {
            base_url: Some(
                serve_status("429 Too Many Requests\r\nRetry-After: 18446744073709551616").await,
            ),
            ..LocalV1Config::default()
        });
        let key = SessionKey {
            agent_id: agent.clone(),
            harness_key: "local-v1".into(),
            provider_key: "local".into(),
            account_key: rig.account.clone(),
        };
        let launch = adapter
            .spawn(
                &key,
                &LaunchSpec::default(),
                &SessionBinding::fresh(Prepared::default()),
            )
            .await
            .expect("launch");
        let refusal = adapter
            .deliver_turn(
                &launch,
                &TurnRequest {
                    attempt: attempt_of(agent),
                    thread_id: rig.agent(agent).thread_id,
                    text: "hi".into(),
                    replay: None,
                },
            )
            .await
            .expect_err("HTTP 429");
        let PoolError::Refused { signal, .. } = refusal else {
            panic!("expected a typed refusal, got {refusal:?}");
        };
        rig.close(agent, *signal).await.expect("close");
        let fake = Arc::new(FakeAdapter::new("fake", RuntimeClass::PerSessionSubprocess));
        fake.script_probe(ProbeOutcome::Reachable);
        rig.clock.advance(chrono::Duration::seconds(61));
        let report = supervisor(&rig, Some(fake.clone())).round().await;
        assert_eq!(probes(&fake), 0);
        assert!(report.resumed.is_empty(), "{report:?}");
        assert!(
            rig.meta(agent).hold.is_some(),
            "an unusable wait never becomes the burst default"
        );
    }

    #[tokio::test]
    async fn reachability_counts_any_answer_below_500_but_429() {
        for (status, outcome) in [
            ("401 Unauthorized", ProbeOutcome::Reachable),
            ("404 Not Found", ProbeOutcome::Reachable),
            ("429 Too Many Requests", ProbeOutcome::Unreachable),
            ("503 Service Unavailable", ProbeOutcome::Unreachable),
        ] {
            assert_eq!(
                probe_base(&serve_status(status).await).await,
                outcome,
                "{status}"
            );
        }
        assert_eq!(
            probe_base("https://user@host").await,
            ProbeOutcome::Unsupported
        );
    }
}
