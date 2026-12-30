use std::sync::Arc;

use akort_proto::v1::{
    self, AccountHealth, AccountLifecycleStatus as Status, AgentState, ErrorClass, IssueCode,
};
use rusqlite::params;

use crate::clock::ManualClock;
use crate::daemon::test_support::put_session;
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::issue;
use crate::fixture::{at, ids};
use crate::mission::set_agent_state;
use crate::scheduler::*;
use crate::staging::STAGED_BATCH_KIND;
use crate::state::{AgentMeta, PendingRouteSwitch, account_health, account_status, agent_state};

fn stage_task(target: v1::Target, text: &str) -> v1::StageBatchRequest {
    v1::StageBatchRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            target: Some(target),
            device_id: "desktop-local".into(),
            ..Default::default()
        }),
        batch_id: format!("task-{}", uuid::Uuid::now_v7()),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        digest: crate::staging::digest(text.as_bytes()),
        chunk: text.as_bytes().to_vec(),
        final_chunk: true,
    }
}

fn phase(receipt: &v1::Receipt) -> Option<v1::ReceiptPhase> {
    receipt
        .phase
        .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok())
}

fn spawn_implementer() -> v1::SpawnRequest {
    v1::SpawnRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            target: Some(v1::Target {
                environment_id: ids::ENV_LOCAL.into(),
                mission_id: Some(ids::MISSION_LIVE.into()),
                ..Default::default()
            }),
            device_id: "desktop-local".into(),
            ..Default::default()
        }),
        parent_id: ids::AGENT_COORDINATOR.into(),
        role_key: "implementer".into(),
        owned_files: vec!["src/f0.rs".into()],
        action: Some(v1::SpawnAction::Implement as i32),
        ..Default::default()
    }
}

struct Rig {
    dir: std::path::PathBuf,
    daemon: Arc<AkortDaemon>,
    agent: String,
    thread: String,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn idle_coordinator_rig(state: crate::session_store::HandleState) -> Rig {
    let dir = std::env::temp_dir().join(format!("akort-admission-{}", uuid::Uuid::now_v7()));
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    let agent = ids::AGENT_COORDINATOR.to_owned();
    let thread = daemon.read(|s| s.tables.agents[ids::AGENT_COORDINATOR].thread_id.clone());
    let (a, t) = (agent.clone(), thread.clone());
    daemon
        .host(move |tx| {
            let backlog: Vec<String> = tx
                .rows::<v1::QueueItem>()
                .iter()
                .filter(|(_, item)| item.thread_id == t)
                .map(|(id, _)| id.clone())
                .collect();
            for id in backlog {
                tx.remove::<v1::QueueItem>(&id);
            }
            let waves: Vec<String> = tx
                .rows::<v1::Wave>()
                .iter()
                .filter(|(_, wave)| wave.parent_id == a)
                .map(|(id, _)| id.clone())
                .collect();
            for id in waves {
                tx.remove::<v1::Wave>(&id);
            }
            set_agent_state(tx, &a, AgentState::Waiting)?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("idle coordinator");
    put_session(&daemon, &agent, state).await;
    Rig {
        dir,
        daemon,
        agent,
        thread,
    }
}

impl Rig {
    fn target(&self) -> v1::Target {
        v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            thread_id: Some(self.thread.clone()),
            entity_id: Some(self.agent.clone()),
            ..Default::default()
        }
    }

    async fn send(&self, actor: &crate::daemon::Actor, text: &str) -> (v1::Receipt, String) {
        let stage = stage_task(self.target(), text);
        let batch_id = stage.batch_id.clone();
        let staged = self.daemon.submit(actor, stage).await.expect("stage");
        assert_ne!(
            phase(&staged),
            Some(v1::ReceiptPhase::Rejected),
            "{staged:?}"
        );
        let receipt = self
            .daemon
            .submit(
                actor,
                v1::SendRequest {
                    meta: Some(v1::CommandMeta {
                        client_request_id: uuid::Uuid::now_v7().to_string(),
                        target: Some(self.target()),
                        device_id: "desktop-local".into(),
                        ..Default::default()
                    }),
                    message_ref: Some(v1::Ref {
                        kind: STAGED_BATCH_KIND.into(),
                        id: batch_id.clone(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("send");
        (receipt, batch_id)
    }

    fn delivered(&self) -> Vec<String> {
        let rows = self.daemon.transcript_rows(&self.thread).expect("rows");
        rows.into_iter()
            .filter_map(|item| match item.body {
                Some(v1::transcript_item::Body::Text(text)) => Some(text.text),
                _ => None,
            })
            .collect()
    }
}

#[tokio::test]
async fn send_while_hibernating_is_delivered_without_a_hold() {
    use crate::session_store::HandleState;
    let rig = idle_coordinator_rig(HandleState::Hibernating).await;
    let mut expected = rig.delivered();
    let (receipt, _) = rig.send(&crate::daemon::Actor::owner(), "cold hello").await;
    assert_ne!(
        phase(&receipt),
        Some(v1::ReceiptPhase::Rejected),
        "{receipt:?}"
    );
    assert_ne!(
        receipt.result.as_ref().map(|r| r.kind.as_str()),
        Some("outbox")
    );
    expected.push("cold hello".into());
    assert_eq!(rig.delivered(), expected);
}

/// What happens to the source row of the rig's account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceChange {
    /// Stands for corruption: a source is never deleted.
    Delete,
    TurnOff,
    TurnOn,
}

/// Agents mid-turn on one account, closed through the outage close as the turn ledger would.
pub(crate) struct OutageRig {
    pub daemon: Arc<AkortDaemon>,
    pub dir: std::path::PathBuf,
    pub clock: Arc<ManualClock>,
    pub account: String,
    pub agents: Vec<String>,
}

impl Drop for OutageRig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn network_signal() -> crate::ProviderSignal {
    crate::ProviderSignal {
        network_failure: true,
        reason_code: "connect_refused".into(),
        ..Default::default()
    }
}

pub(crate) fn rate_signal(retry_after_ms: u64) -> crate::ProviderSignal {
    crate::ProviderSignal {
        http_status: Some(429),
        retry_after_ms: Some(retry_after_ms),
        reason_code: "rate_limited".into(),
        ..Default::default()
    }
}

pub(crate) fn quota_signal(resets_at: chrono::DateTime<chrono::Utc>) -> crate::ProviderSignal {
    crate::ProviderSignal {
        http_status: Some(429),
        quota_window: Some(crate::QuotaWindowKind::FiveHour),
        resets_at: Some(resets_at),
        reason_code: "quota".into(),
        ..Default::default()
    }
}

pub(crate) fn attempt_of(agent: &str) -> crate::pool::TurnAttempt {
    crate::pool::TurnAttempt {
        intent_key: format!("send:{agent}:o1"),
        turn_id: format!("turn-{agent}-o1"),
        turn_generation: 1,
    }
}

impl OutageRig {
    pub(crate) async fn new(label: &str, agents: usize) -> Self {
        let dir = std::env::temp_dir().join(format!("akort-{label}-{}", uuid::Uuid::now_v7()));
        let clock = Arc::new(ManualClock::new(at(10, 50)));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(clock.clone())
                .with_atlas_seed(),
        )
        .expect("open seeded daemon");
        let mut rig = Self {
            daemon,
            dir,
            clock,
            account: String::new(),
            agents: Vec::new(),
        };
        for _ in 0..agents {
            let receipt = rig
                .daemon
                .submit(&crate::daemon::Actor::owner(), spawn_implementer())
                .await
                .expect("submit spawn");
            let agent = receipt.result.expect("child ref").id;
            let shared = rig.account.clone();
            let (agent_id, account) = (agent.clone(), shared.clone());
            let account = rig
                .daemon
                .host(move |tx| {
                    let mut pin = tx.get::<v1::Pin>(&agent_id).cloned().expect("pin");
                    if !account.is_empty() {
                        pin.account_key = account;
                        tx.put(pin.clone());
                    }
                    let attempt = attempt_of(&agent_id);
                    let meta = tx.internal().agents.get_mut(&agent_id).expect("meta");
                    meta.turn_id = attempt.turn_id.clone();
                    meta.turn_generation = attempt.turn_generation;
                    meta.turn_settled = false;
                    meta.active_attempt = Some(crate::state::ActiveAttempt {
                        intent_key: attempt.intent_key.clone(),
                        turn_id: attempt.turn_id.clone(),
                        turn_generation: attempt.turn_generation,
                        kind: crate::state::AttemptKind::Send,
                        key: Default::default(),
                        session_gen: 1,
                        session_bind_token: "bind".into(),
                        pin_generation: pin.generation,
                        phase: crate::state::AttemptPhase::Accepted {
                            provider_turn_id: None,
                        },
                    });
                    set_agent_state(tx, &agent_id, AgentState::Running)?;
                    Ok(pin.account_key)
                })
                .await
                .expect("host")
                .expect("start turn");
            rig.account = account;
            rig.agents.push(agent);
        }
        rig
    }

    /// Leaves the rig's account as the only enabled source, so a quota hold has nowhere to fail over to.
    pub(crate) async fn disable_other_sources(&self) {
        let account = self.account.clone();
        self.daemon
            .host(move |tx| {
                crate::storage::commit_check::expect_silent_change(tx);
                let sql = "UPDATE account_sources SET enabled = 0 WHERE account_id != ?1";
                tx.sql.execute(sql, [&account]).expect("disable sources");
                Ok(())
            })
            .await
            .expect("host")
            .expect("isolate the account");
    }

    pub(crate) async fn change_source(&self, change: SourceChange) {
        let account = self.account.clone();
        self.daemon
            .host(move |tx| {
                crate::storage::commit_check::expect_silent_change(tx);
                let sql = match change {
                    SourceChange::Delete => {
                        tx.sql
                            .execute_batch("DROP TRIGGER account_sources_never_deleted")
                            .expect("drop the delete guard");
                        "DELETE FROM account_sources WHERE account_id = ?1"
                    }
                    SourceChange::TurnOff => {
                        "UPDATE account_sources SET enabled = 0 WHERE account_id = ?1"
                    }
                    SourceChange::TurnOn => {
                        "UPDATE account_sources SET enabled = 1 WHERE account_id = ?1"
                    }
                };
                let changed = tx.sql.execute(sql, [&account]).expect("change the source");
                assert_eq!(changed, 1);
                Ok(())
            })
            .await
            .expect("host")
            .expect("change the source");
    }

    pub(crate) async fn set_endpoint(&self, url: &str) {
        let (account, url) = (self.account.clone(), url.to_owned());
        self.daemon
            .host(move |tx| {
                tx.internal().accounts.entry(account).or_default().endpoint =
                    Some(crate::state::AccountEndpoint { url, secret: None });
                Ok(())
            })
            .await
            .expect("host")
            .expect("route endpoint");
    }

    pub(crate) async fn close(
        &self,
        agent: &str,
        signal: crate::ProviderSignal,
    ) -> Result<(), crate::error::Rejection> {
        let agent = agent.to_owned();
        self.daemon
            .host(move |tx| {
                let pin_generation = tx.get::<v1::Pin>(&agent).expect("pin").generation;
                let attempt = attempt_of(&agent);
                outage_terminal_in_tx(
                    tx,
                    &crate::settle::OutageClose {
                        agent_id: &agent,
                        attempt: &attempt,
                        pin_generation,
                        signal: &signal,
                    },
                )
            })
            .await
            .expect("host")
    }

    pub(crate) async fn recover(&self, proof: ProofClass, epoch: u64) -> Recovery {
        let account = self.account.clone();
        self.daemon
            .host(move |tx| recover_account_in_tx(tx, &account, proof, epoch))
            .await
            .expect("host")
            .expect("recover")
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.daemon
            .read(|state| account_probe_epoch(state, &self.account))
    }

    pub(crate) fn meta(&self, agent: &str) -> AgentMeta {
        self.daemon
            .read(|state| state.internal.agents.get(agent).cloned().expect("meta"))
    }

    pub(crate) fn agent(&self, agent: &str) -> v1::Agent {
        self.daemon
            .read(|state| state.get::<v1::Agent>(agent).cloned().expect("agent"))
    }

    pub(crate) fn account_row(&self) -> v1::Account {
        self.daemon.read(|state| {
            state
                .get::<v1::Account>(&self.account)
                .cloned()
                .expect("account")
        })
    }

    pub(crate) fn resume_wakes(&self, agent: &str) -> usize {
        self.meta(agent)
            .system_inbox
            .iter()
            .filter(|wake| wake.key.starts_with("outage-resumed:"))
            .count()
    }
}

fn resumed(recovery: &Recovery) -> Vec<String> {
    match recovery {
        Recovery::Applied { resumed, .. } => resumed.clone(),
        Recovery::Stale => panic!("stale recovery"),
    }
}

#[tokio::test]
async fn pending_route_kept_through_outage_close() {
    let rig = OutageRig::new("outage-close-pending", 1).await;
    let agent = rig.agents[0].clone();
    let pending = PendingRouteSwitch {
        route_bytes: Vec::new(),
        account_key: None,
        context_policy: 0,
        requested_generation: 0,
        command_id: "route-1".into(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
    };
    let (id, kept) = (agent.clone(), pending.clone());
    rig.daemon
        .host(move |tx| {
            let meta = tx.internal().agents.get_mut(&id).expect("meta");
            meta.pending_route = Some(kept);
            meta.failback_pending = true;
            Ok(())
        })
        .await
        .expect("host")
        .expect("arm pending route");
    let pin_before = rig.daemon.read(|s| s.tables.pins[&agent].clone());
    let epoch = rig.epoch();
    rig.close(&agent, network_signal()).await.expect("close");
    let meta = rig.meta(&agent);
    assert_eq!(
        meta.pending_route,
        Some(pending),
        "an outage is not an affirmative settle"
    );
    assert!(meta.failback_pending);
    assert!(meta.turn_settled);
    assert_eq!(meta.active_attempt, None);
    assert!(matches!(
        meta.hold.as_ref().map(|hold| &hold.reason),
        Some(crate::state::HoldReason::Outage { account, class, .. })
            if *account == rig.account && *class == ErrorClass::TransientNetwork as i32
    ));
    let agent_row = rig.agent(&agent);
    assert_eq!(agent_state(&agent_row), Some(AgentState::Waiting));
    assert!(agent_row.overlay.is_some());
    assert_eq!(rig.epoch(), epoch + 1);
    assert_eq!(
        rig.daemon.read(|s| s.tables.pins[&agent].clone()),
        pin_before
    );
    assert_eq!(
        account_health(&rig.account_row()),
        Some(AccountHealth::Unhealthy)
    );
}

#[tokio::test]
async fn stale_probe_epoch_rejected_and_resume_wakes_once() {
    let rig = OutageRig::new("outage-stale-epoch", 1).await;
    let agent = rig.agents[0].clone();
    let before = rig.epoch();
    rig.close(&agent, network_signal()).await.expect("close");
    assert_eq!(
        rig.recover(ProofClass::Network, before).await,
        Recovery::Stale
    );
    assert!(
        rig.meta(&agent).hold.is_some(),
        "a stale proof resumes nothing"
    );
    assert_eq!(rig.resume_wakes(&agent), 0);
    let recovery = rig.recover(ProofClass::Network, rig.epoch()).await;
    assert_eq!(
        recovery,
        Recovery::Applied {
            resumed: vec![agent.clone()],
            green: true
        }
    );
    assert_eq!(rig.meta(&agent).hold, None);
    assert!(rig.agent(&agent).overlay.is_none());
    assert_eq!(
        account_health(&rig.account_row()),
        Some(AccountHealth::Healthy)
    );
    assert_eq!(
        resumed(&rig.recover(ProofClass::Network, rig.epoch()).await),
        Vec::<String>::new()
    );
    assert_eq!(rig.resume_wakes(&agent), 1);
}

#[tokio::test]
async fn quota_hold_waits_for_reset_not_probe() {
    let rig = OutageRig::new("outage-quota-reset", 1).await;
    rig.disable_other_sources().await;
    let agent = rig.agents[0].clone();
    let reset = at(11, 50);
    rig.close(&agent, quota_signal(reset)).await.expect("close");
    assert_eq!(
        account_status(&rig.account_row()),
        Some(Status::AccountStatusCooldown)
    );
    let epoch = rig.epoch();
    assert!(resumed(&rig.recover(ProofClass::Network, epoch).await).is_empty());
    assert!(resumed(&rig.recover(ProofClass::Timer, epoch).await).is_empty());
    assert!(rig.meta(&agent).hold.is_some());
    rig.clock.set(reset);
    assert_eq!(
        resumed(&rig.recover(ProofClass::Timer, epoch).await),
        vec![agent.clone()]
    );
    assert_eq!(
        account_status(&rig.account_row()),
        Some(Status::AccountStatusActive)
    );
}

#[tokio::test]
async fn explicit_quota_without_reset_stays_held_until_owner() {
    let rig = OutageRig::new("outage-quota-no-reset", 1).await;
    let agent = rig.agents[0].clone();
    let spend_limit = crate::ProviderSignal {
        http_status: Some(429),
        quota_window: Some(crate::QuotaWindowKind::Weekly),
        reason_code: "codex:apiKeySpendLimitExceeded".into(),
        ..Default::default()
    };
    rig.close(&agent, spend_limit).await.expect("close");
    assert!(matches!(
        rig.meta(&agent).hold.map(|hold| hold.reason),
        Some(crate::state::HoldReason::Outage { class, resets_at: None, retry_after_until_ms: None, .. })
            if class == ErrorClass::MacroQuotaExhausted as i32
    ));
    assert_ne!(
        account_status(&rig.account_row()),
        Some(Status::AccountStatusCooldown),
        "no reset evidence, no cooldown"
    );
    rig.clock.advance(chrono::Duration::days(8));
    assert!(resumed(&rig.recover(ProofClass::Timer, rig.epoch()).await).is_empty());
    assert!(resumed(&rig.recover(ProofClass::Network, rig.epoch()).await).is_empty());
    assert!(
        rig.meta(&agent).hold.is_some(),
        "only an Owner resume releases it"
    );
}

#[tokio::test]
async fn mixed_network_and_quota_holds_one_account() {
    let rig = OutageRig::new("outage-mixed", 2).await;
    let (net, rate) = (rig.agents[0].clone(), rig.agents[1].clone());
    rig.close(&net, network_signal())
        .await
        .expect("network close");
    rig.close(&rate, rate_signal(30_000))
        .await
        .expect("rate close");
    rig.clock.advance(chrono::Duration::seconds(30));
    let recovery = rig.recover(ProofClass::Network, rig.epoch()).await;
    assert_eq!(resumed(&recovery), vec![net.clone()]);
    assert!(
        rig.meta(&rate).hold.is_some(),
        "a reachability proof never resumes a rate hold"
    );
    assert!(
        rig.agent(&rate).overlay.is_some(),
        "green never clears a held overlay"
    );
    assert_eq!(rig.resume_wakes(&rate), 0);
    assert_eq!(
        resumed(&rig.recover(ProofClass::Timer, rig.epoch()).await),
        vec![rate.clone()]
    );
}

#[tokio::test]
async fn green_waits_for_every_network_hold() {
    let rig = OutageRig::new("outage-green-gate", 2).await;
    let (held, other) = (rig.agents[0].clone(), rig.agents[1].clone());
    rig.close(&held, network_signal()).await.expect("close");
    let account = rig.account.clone();
    rig.daemon
        .host(move |tx| report_green(tx, &account))
        .await
        .expect("host")
        .expect("green");
    assert_eq!(
        account_health(&rig.account_row()),
        Some(AccountHealth::Unhealthy)
    );
    assert!(rig.meta(&held).hold.is_some());
    assert!(rig.agent(&held).overlay.is_some());
    assert!(rig.meta(&other).hold.is_none());
}

#[tokio::test]
async fn an_explicit_green_report_refuses_an_account_without_a_source() {
    let rig = OutageRig::new("outage-green-sourceless", 1).await;
    rig.change_source(SourceChange::Delete).await;
    let before = rig.account_row();
    let account = rig.account.clone();
    let refused = rig
        .daemon
        .host(move |tx| report_green(tx, &account))
        .await
        .expect("host")
        .expect_err("refused");
    assert_eq!(refused.code(), Some(IssueCode::NotFound));
    assert_eq!(rig.account_row(), before);
}

/// Claims `agent`'s Send at `claim_generation` and turns its attempt back into the reservation a delivery holds.
async fn claim_reserved(rig: &OutageRig, agent: &str, claim_generation: i64) {
    let agent = agent.to_owned();
    rig.daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, payload, state, claim_generation, created_cursor, target_kind, target_id)
                         VALUES (?1, ?2, CAST(json_object('origin', json_object('turn_gen', 1, 'pin_gen', 1)) AS BLOB), 'claimed', ?3, 0, 'agents', ?4)",
                    params![
                        attempt_of(&agent).intent_key,
                        crate::mission::OUTBOX_KIND_SEND,
                        claim_generation,
                        agent
                    ],
                )
                .map_err(|_| issue(IssueCode::Unsupported))?;
            let meta = tx.internal().agents.get_mut(&agent).expect("meta");
            if let Some(active) = meta.active_attempt.as_mut() {
                active.phase = crate::state::AttemptPhase::Reserved;
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("claim");
}

async fn refuse(
    rig: &OutageRig,
    agent: &str,
    claim_generation: u64,
    pin_offset: u64,
    signal: crate::ProviderSignal,
) -> bool {
    let agent = agent.to_owned();
    rig.daemon
        .host(move |tx| {
            let pin_generation = tx.get::<v1::Pin>(&agent).expect("pin").generation + pin_offset;
            let attempt = attempt_of(&agent);
            let claim = crate::session_store::OutboxClaim {
                intent_key: attempt.intent_key.clone(),
                claim_generation,
            };
            outage_rejected_in_tx(tx, &agent, &claim, &attempt, pin_generation, &signal)
        })
        .await
        .expect("host")
        .expect("refuse")
}

async fn outbox_state(rig: &OutageRig, agent: &str) -> String {
    let key = attempt_of(agent).intent_key;
    rig.daemon
        .host(move |tx| {
            tx.sql
                .query_row(
                    "SELECT state FROM outbox WHERE intent_key = ?1",
                    [key],
                    |row| row.get(0),
                )
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("state")
}

#[tokio::test]
async fn stale_refusals_leave_the_new_owner_untouched() {
    let rig = OutageRig::new("outage-refusal-fences", 3).await;
    let (moved, regranted, accepted) = (
        rig.agents[0].clone(),
        rig.agents[1].clone(),
        rig.agents[2].clone(),
    );
    for agent in [&moved, &regranted, &accepted] {
        claim_reserved(&rig, agent, 2).await;
    }
    let id = accepted.clone();
    rig.daemon
        .host(move |tx| {
            let meta = tx.internal().agents.get_mut(&id).expect("meta");
            meta.active_attempt.as_mut().expect("attempt").phase =
                crate::state::AttemptPhase::Accepted {
                    provider_turn_id: None,
                };
            Ok(())
        })
        .await
        .expect("host")
        .expect("accept");
    let epoch = rig.epoch();
    assert!(
        !refuse(&rig, &moved, 2, 1, rate_signal(30_000)).await,
        "moved pin"
    );
    assert!(
        !refuse(&rig, &regranted, 1, 0, rate_signal(30_000)).await,
        "regranted claim"
    );
    assert!(
        !refuse(&rig, &accepted, 2, 0, rate_signal(30_000)).await,
        "accepted, not reserved"
    );
    for agent in [&moved, &regranted, &accepted] {
        let meta = rig.meta(agent);
        assert_eq!(meta.hold, None, "{agent}");
        assert!(
            meta.active_attempt.is_some(),
            "{agent}: the owner's attempt is kept"
        );
        assert_eq!(outbox_state(&rig, agent).await, "claimed", "{agent}");
        assert!(rig.agent(agent).overlay.is_none(), "{agent}");
    }
    assert_eq!(rig.epoch(), epoch);
    let fresh = moved.clone();
    assert!(
        refuse(&rig, &fresh, 2, 0, rate_signal(30_000)).await,
        "a current refusal holds"
    );
    assert_eq!(outbox_state(&rig, &fresh).await, "pending");
    assert_eq!(rig.meta(&fresh).active_attempt, None);
}

#[tokio::test]
async fn out_of_range_retry_after_is_no_evidence() {
    let rig = OutageRig::new("outage-retry-range", 1).await;
    let agent = rig.agents[0].clone();
    rig.close(&agent, rate_signal(u64::MAX))
        .await
        .expect("an unrepresentable wait never panics the writer");
    assert!(matches!(
        rig.meta(&agent).hold.map(|hold| hold.reason),
        Some(crate::state::HoldReason::Outage {
            retry_after_until_ms: None,
            ..
        })
    ));
    assert!(rig.agent(&agent).overlay.is_some());
    rig.clock.advance(chrono::Duration::days(30));
    assert!(
        resumed(&rig.recover(ProofClass::Timer, rig.epoch()).await).is_empty(),
        "no evidence: held until the Owner"
    );
    let id = agent.clone();
    let reported = rig
        .daemon
        .host(move |tx| {
            let pin = tx.get::<v1::Pin>(&id).expect("pin").generation;
            report_provider_error(
                tx,
                &id,
                pin,
                &v1::ProviderError {
                    class: Some(ErrorClass::MicroRateLimit as i32),
                    retry_after_ms: Some(i64::MAX as u64),
                    ..Default::default()
                },
            )
        })
        .await;
    assert!(reported.is_ok(), "{reported:?}");
    let near = rig.daemon.now();
    assert_eq!(
        retry_at(near, Some(1_000)),
        RetryAt::At(near + chrono::Duration::seconds(1))
    );
    assert_eq!(retry_at(near, Some(u64::MAX)), RetryAt::OutOfRange);
    assert_eq!(retry_at(near, Some(i64::MAX as u64)), RetryAt::OutOfRange);
    assert_eq!(retry_at(near, None), RetryAt::Absent);
}

#[test]
fn resume_text_is_extractive_and_small() {
    let hold = OutageHold {
        agent_id: "a".into(),
        account: "x".repeat(10_000),
        class: ErrorClass::ProviderOutage,
        proof: ProofClass::Network,
        deadline_ms: None,
        since_ms: at(10, 50).timestamp_millis(),
    };
    let text = outage_resume_text(&hold, ProofClass::Network, at(11, 0));
    assert!(text.len() < 4_000, "{}", text.len());
    assert!(text.contains("PROVIDER_OUTAGE"), "{text}");
    assert!(text.contains("2026-12-05T10:50:00Z"), "{text}");
}
