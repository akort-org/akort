//! An approved route held because its Local /v1 account lost its endpoint, and what a start that brings it back does.

use std::time::Duration;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_harness::hibernation::Hibernator;
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::SettlementBridge;
use akort_daemon_kernel::session::RuntimeClass;
use akort_daemon_mission::harness::session_store as store;
use akort_daemon_runtime::bound;
use akort_daemon_supervisor::cliproxy_refresh::recover_moves_async;
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_providers::pool::{FakeAdapter, FakeCall, TurnAttempt, TurnObserver, TurnOutcome};
use akort_providers::registry::RuntimeTable;

use super::*;

const QUESTION: &str = "held-question";

type Card = (String, v1::ModelApprovalBinding);

/// Every model card of `child`, decided or not, and the ones still open.
fn cards(host: &Host, child: &str) -> (usize, Vec<Card>) {
    host.daemon.read(|state| {
        let requests = state.rows::<v1::OwnerRequest>().values();
        let cards = requests.filter_map(|request| match request.body.as_ref() {
            Some(v1::owner_request::Body::ModelApproval(body)) if request.source_id == child => {
                Some((request, body))
            }
            _ => None,
        });
        let cards: Vec<_> = cards.collect();
        let open = cards.iter().filter(|(row, _)| row.resolution.is_none());
        let open = open.map(|(row, body)| {
            let id = row.r#ref.clone().expect("card ref").id;
            (id, body.binding.clone().expect("card binding"))
        });
        (cards.len(), open.collect())
    })
}

fn is_parked(host: &Host, child: &str) -> bool {
    let daemon = &host.daemon;
    daemon.read(|state| state.internal.agents[child].pending_route.is_some())
}

/// How many turns of `child` were started.
fn started(host: &Host, child: &str) -> i64 {
    let sql = format!(
        "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_kind = 'agents' AND target_id = '{child}'"
    );
    common::count(&host.daemon, &sql)
}

async fn ask_question(host: &Host, child: &str) {
    let child = child.to_owned();
    let asked = host.daemon.host(move |tx| {
        let body = v1::owner_request::Body::Escalation(v1::EscalationBody::default());
        tx.put(v1::OwnerRequest {
            r#ref: Some(tx.make_ref("requests", QUESTION, 1)),
            source_id: child,
            blocking: true,
            body: Some(body),
            ..Default::default()
        });
        Ok(())
    });
    asked.await.expect("host").expect("question");
}

async fn answer_question(host: &Host) {
    let answer = v1::request_answer::Answer::OptionKey("go".into());
    let request = v1::AnswerRequestRequest {
        meta: common::meta(common::local(), 0),
        request_id: QUESTION.into(),
        answer: Some(v1::RequestAnswer {
            answer: Some(answer),
        }),
    };
    let answered = host.daemon.submit(&owner(), request).await;
    assert_accepted(&answered.expect("answer"));
}

#[tokio::test]
async fn a_returning_endpoint_asks_the_owner_once_and_the_new_approval_runs_the_task_once() {
    let host = Host::new("route-held");
    let key = account_secret_ref(SecretScheme::Vault, "local_v1", ACCOUNT);
    host.add(GPU, Some(key)).await;
    let flag = flags(FLAG);
    host.start_with(&flag).await;
    host.route_implementers(true).await;
    let (child, card) = host.spawned().await;
    ask_question(&host, &child).await;
    assert_accepted(&host.approve(&card.expect("a gated model")).await);
    assert!(is_parked(&host, &child), "the question still blocks it");

    host.start_with(&Flags::new()).await;
    assert_eq!(host.stored().0, None);
    answer_question(&host).await;
    assert!(
        is_parked(&host, &child),
        "held: its account has no endpoint"
    );
    assert_eq!(cards(&host, &child), (1, vec![]));
    assert_eq!(started(&host, &child), 0);

    // The returning flag bumps the generation, so the old approval no longer covers the account.
    for start in 1..=2 {
        host.start_with(&flag).await;
        assert_eq!(host.stored().0.as_deref(), Some(FLAG));
        let (all, open) = cards(&host, &child);
        assert_eq!((all, open.len()), (2, 1), "start {start}: asked once");
        assert!(is_parked(&host, &child));
        assert_eq!(started(&host, &child), 0);
    }

    let (_, open) = cards(&host, &child);
    assert_accepted(&host.approve(&open[0]).await);
    for start in [false, true] {
        if start {
            host.start_with(&flag).await;
        }
        assert!(!is_parked(&host, &child));
        let pin =
            |state: &akort_daemon_kernel::state::DaemonState| state.get::<v1::Pin>(&child).cloned();
        assert_eq!(host.daemon.read(pin).expect("pin").account_key, ACCOUNT);
        assert_eq!(started(&host, &child), 1, "start={start}");
        assert_eq!(cards(&host, &child), (2, vec![]));
    }
    host.daemon.shutdown();
}

struct DefaultSpecs;

impl LaunchSpecSource for DefaultSpecs {
    fn launch_spec(
        &self,
        _state: &akort_daemon_kernel::state::DaemonState,
        _key: &SessionKey,
    ) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec::default())
    }
}

/// The provider hosts, which outlive a restart of the daemon.
struct Providers {
    claude: Arc<FakeAdapter>,
    local: Arc<FakeAdapter>,
}

impl Providers {
    fn new() -> Self {
        let fake = |key| Arc::new(FakeAdapter::new(key, RuntimeClass::Multiplexed));
        Self {
            claude: fake(ids::HARNESS_CLAUDE),
            local: fake(ids::HARNESS_LOCAL_V1),
        }
    }

    /// How often `text` reached the Claude host and the Local /v1 host.
    fn delivered(&self, text: &str) -> (usize, usize) {
        let times = |fake: &FakeAdapter| {
            let turns = fake.delivered_turns();
            turns.iter().filter(|turn| turn.text.contains(text)).count()
        };
        (times(&self.claude), times(&self.local))
    }
}

/// What akortd runs over one open daemon to deliver work.
struct Runtime {
    daemon: Arc<AkortDaemon>,
    ledger: Arc<TurnLedger>,
    hibernator: Arc<Hibernator>,
    runner: PoolRunner,
}

impl Runtime {
    fn new(host: &Host, providers: &Providers) -> Self {
        let daemon = host.daemon.clone();
        let ledger = Arc::new(TurnLedger::new(daemon.clone()));
        let table = RuntimeTable::empty()
            .with(providers.claude.clone())
            .with(providers.local.clone());
        let sampler = Arc::new(FakeSampler::new(10.0));
        let procfs = Arc::new(ProcfsHost);
        let hibernator = Hibernator::new(daemon.clone(), sampler, common::clock(), procfs)
            .with_registry(&table)
            .with_launch_specs(Arc::new(DefaultSpecs));
        let hibernator = Arc::new(hibernator);
        let runner = PoolRunner::new(daemon.clone(), &table, hibernator.clone(), ledger.clone());
        Self {
            daemon,
            ledger,
            hibernator,
            runner,
        }
    }

    /// One pass of the outbox worker.
    async fn drain(&self) {
        let gate = self.hibernator.clone();
        let drained = self.daemon.drain_agent_outbox_gated(&self.runner, gate);
        let report = drained.await.expect("drain");
        assert_eq!((report.failed, report.uncertain), (0, 0), "{report:?}");
    }

    /// Ends the turn the provider runs for `agent`, if it runs one.
    async fn finish_turn(&self, agent: &str) {
        let open = self
            .daemon
            .read(|state| state.internal.agents[agent].active_attempt.clone());
        let Some(open) = open else { return };
        let Some(ticket) = self.ledger.ticket(&open.intent_key) else {
            return;
        };
        let attempt = TurnAttempt {
            intent_key: open.intent_key,
            turn_id: open.turn_id,
            turn_generation: open.turn_generation,
        };
        SettlementBridge::new(self.ledger.clone())
            .on_turn_settled(agent, &attempt, TurnOutcome::Completed)
            .await;
        let settled = tokio::time::timeout(LIMIT, ticket.wait()).await;
        settled.expect("the turn settles in time");
    }

    /// Runs the worker until `done`, ending turns as they start when `finish` says so.
    async fn work_until(&self, agent: &str, finish: bool, what: &str, done: impl Fn() -> bool) {
        let end = tokio::time::Instant::now() + LIMIT;
        while !done() {
            assert!(tokio::time::Instant::now() < end, "never: {what}");
            self.drain().await;
            if finish {
                self.finish_turn(agent).await;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }
}

const LIMIT: Duration = Duration::from_secs(10);

async fn gate_local_model(host: &Host, require_approval: bool) {
    let gated = host.daemon.host(move |tx| {
        let now_ms = tx.now.timestamp_millis();
        let (role, model) = ("implementer", ids::MODEL_QWEN);
        governance::put_policy(tx.sql, role, model, require_approval, None, now_ms)
            .map(drop)
            .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))
    });
    gated.await.expect("host").expect("model policy");
}

/// An idle implementer on Claude with a warm session.
async fn idle_on_claude(host: &Host, runtime: &Runtime) -> (String, v1::Pin) {
    let routed = host.daemon.host(|tx| {
        let claude = v1::RouteTarget {
            harness_key: ids::HARNESS_CLAUDE.into(),
            model_key: ids::MODEL_CLAUDE_OPUS.into(),
            pool_key: ids::POOL_CLAUDE.into(),
            ..local_route()
        };
        tx.put(v1::FallbackPolicy {
            r#ref: Some(tx.make_ref("policies", "policy-implementer", 1)),
            scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
            primary: Some(claude),
            ..Default::default()
        });
        Ok(())
    });
    routed.await.expect("host").expect("Claude primary");
    let request = v1::SpawnRequest {
        meta: common::meta(common::mission(ids::MISSION_LIVE), 0),
        parent_id: ids::AGENT_COORDINATOR.into(),
        role_key: "implementer".into(),
        owned_files: vec!["src/f0.rs".into()],
        action: Some(v1::SpawnAction::Implement as i32),
        ..Default::default()
    };
    let spawned = host.daemon.submit(&owner(), request).await.expect("spawn");
    assert_accepted(&spawned);
    let agent = spawned.result.expect("agent").id;
    let ended = common::end_turn(&host.daemon, &agent).await;
    ended.expect("the first turn ends");
    let pin = host
        .daemon
        .read(|state| state.get::<v1::Pin>(&agent).cloned())
        .expect("pin");
    let key = SessionKey {
        agent_id: agent.clone(),
        harness_key: ids::HARNESS_CLAUDE.into(),
        provider_key: ids::HARNESS_CLAUDE.into(),
        account_key: pin.account_key.clone(),
    };
    let id = agent.clone();
    let turn = bound::harness::write(&host.daemon, move |tx| Ok(store::turn_fence(tx, &id))).await;
    let launched = runtime.hibernator.launch_fresh(&key, turn.expect("fence"));
    launched.await.expect("a warm session");
    (agent, pin)
}

async fn queue_message(host: &Host, agent: &str, text: &str) {
    let thread = host.daemon.read(|state| {
        let row = state.get::<v1::Agent>(agent).expect("agent");
        row.thread_id.clone()
    });
    let target = v1::Target {
        thread_id: Some(thread),
        entity_id: Some(agent.to_owned()),
        ..common::mission(ids::MISSION_LIVE)
    };
    let message = common::staged_message(&host.daemon, &owner(), target.clone(), text).await;
    let queued = common::queue_send(target, message);
    let queued = host.daemon.submit(&owner(), queued).await;
    assert_accepted(&queued.expect("queue"));
}

const EARLIER: &str = "the earlier message";
const LATER: &str = "the message queued behind the switch";

/// An agent on Claude with an undelivered message, an approved switch to Local /v1 behind it, and a message behind that.
struct Switching {
    host: Host,
    providers: Providers,
    agent: String,
    before: v1::Pin,
    command_id: String,
}

impl Switching {
    async fn new(name: &str) -> Self {
        let providers = Providers::new();
        let host = Host::new(name);
        let key = account_secret_ref(SecretScheme::Vault, "local_v1", ACCOUNT);
        host.add(GPU, Some(key)).await;
        host.start_with(&flags(FLAG)).await;
        let runtime = Runtime::new(&host, &providers);
        let (agent, before) = idle_on_claude(&host, &runtime).await;
        queue_message(&host, &agent, EARLIER).await;
        assert_eq!(started(&host, &agent), 1, "promoted, not delivered yet");
        gate_local_model(&host, true).await;
        let switch = v1::SetAgentRouteRequest {
            meta: common::meta(common::entity(&agent), 0),
            agent_id: agent.clone(),
            target_route: Some(local_route()),
            context_policy: Some(v1::ContextPolicy::Compact as i32),
            apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
            expected_generation: before.generation,
            target_account_key: Some(ACCOUNT.into()),
        };
        let parked = host.daemon.submit(&owner(), switch).await.expect("switch");
        assert_eq!(common::phase(&parked), v1::ReceiptPhase::Accepted);
        let (_, open) = cards(&host, &agent);
        assert_accepted(&host.approve(&open[0]).await);
        queue_message(&host, &agent, LATER).await;
        assert!(is_parked(&host, &agent));
        assert_eq!(started(&host, &agent), 1);
        Self {
            host,
            providers,
            agent,
            before,
            command_id: parked.client_request_id,
        }
    }

    /// Reopens the daemon and takes the steps of akortd's boot in its order, up to the outbox worker.
    async fn rebooted(self) -> (Self, Runtime) {
        let Host { daemon, dir } = self.host;
        common::shutdown(daemon);
        let daemon = common::open_seeded(&dir, common::clock());
        let host = Host { daemon, dir };
        let recovered = recover_moves_async(&host.daemon).await;
        assert_eq!(recovered.expect("move recovery"), 0);
        host.start_with(&flags(FLAG)).await;
        assert_eq!(host.stored().0.as_deref(), Some(FLAG));
        let this = Self { host, ..self };
        assert!(this.is_parked(), "it waits for the earlier message");
        let runtime = Runtime::new(&this.host, &this.providers);
        let booted = runtime.hibernator.reconcile_on_boot().await;
        booted.expect("sessions reconciled");
        let calls = this.providers.claude.calls();
        let mut calls = calls.iter();
        assert!(calls.any(|call| matches!(call, FakeCall::Reattach { .. })));
        assert!(this.is_parked());
        assert_eq!(
            this.providers.delivered(""),
            (0, 0),
            "boot delivers nothing"
        );
        (this, runtime)
    }

    fn is_parked(&self) -> bool {
        is_parked(&self.host, &self.agent)
    }

    fn pin(&self) -> v1::Pin {
        let daemon = &self.host.daemon;
        let pin = daemon.read(|state| state.get::<v1::Pin>(&self.agent).cloned());
        pin.expect("pin")
    }

    async fn switch_receipt(&self) -> v1::Receipt {
        let query = v1::ReceiptQuery {
            environment_id: ids::ENV_LOCAL.into(),
            device_id: owner().device,
            client_request_id: self.command_id.clone(),
        };
        let found = self.host.daemon.get_receipt(&owner(), query).await;
        match found.expect("receipt").lookup {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => receipt,
            other => panic!("the switch has a receipt, got {other:?}"),
        }
    }

    /// Delivers the earlier message; while its turn runs, nothing behind it moves.
    async fn deliver_earlier(&self, runtime: &Runtime) {
        let arrived = || self.providers.delivered(EARLIER) == (1, 0);
        runtime
            .work_until(&self.agent, false, "the earlier message arrives", arrived)
            .await;
        runtime.drain().await;
        assert!(self.is_parked(), "its turn still runs");
        assert_eq!(self.providers.delivered(LATER), (0, 0));
        assert_eq!(self.pin(), self.before);
        let receipt = self.switch_receipt().await;
        assert_eq!(common::phase(&receipt), v1::ReceiptPhase::Accepted);
    }

    /// Ends turns until the later message was delivered as `wanted`, then shows that nothing runs again.
    async fn deliver_later(&self, runtime: &Runtime, wanted: (usize, usize)) {
        let arrived = || self.providers.delivered(LATER) != (0, 0);
        runtime
            .work_until(&self.agent, true, "the later message arrives", arrived)
            .await;
        let settled = self.switch_receipt().await;
        for _ in 0..3 {
            runtime.finish_turn(&self.agent).await;
            runtime.drain().await;
        }
        assert_eq!(self.providers.delivered(LATER), wanted);
        // A handoff to another host may quote it, so only the host that ran it counts.
        assert_eq!(self.providers.delivered(EARLIER).0, 1);
        assert!(!self.is_parked());
        assert_eq!(self.switch_receipt().await, settled, "settled once");
        let asked = cards(&self.host, &self.agent);
        assert_eq!(asked, (1, vec![]), "nobody is asked again");
    }
}

#[tokio::test]
async fn after_a_boot_with_the_same_flag_the_approved_switch_lands_behind_the_earlier_message() {
    let (switching, runtime) = Switching::new("route-held-same").await.rebooted().await;
    switching.deliver_earlier(&runtime).await;
    switching.deliver_later(&runtime, (0, 1)).await;
    let landed = switching.pin();
    assert_eq!(landed.account_key, ACCOUNT);
    assert_eq!(landed.generation, switching.before.generation + 1);
    let receipt = switching.switch_receipt().await;
    assert_eq!(common::phase(&receipt), v1::ReceiptPhase::Completed);
    drop(runtime);
    switching.host.daemon.shutdown();
}

/// F562/F571: the approval covered the endpoint of its generation, so the switch never lands on the returned one.
#[tokio::test]
async fn an_endpoint_that_returns_at_boot_ends_the_approved_switch_and_the_queue_stays_on_the_pin()
{
    let switching = Switching::new("route-held-returns").await;
    switching.host.start_with(&Flags::new()).await;
    assert_eq!(switching.host.stored().0, None);
    assert!(switching.is_parked());
    let (switching, runtime) = switching.rebooted().await;
    switching.deliver_earlier(&runtime).await;
    switching.deliver_later(&runtime, (1, 0)).await;
    assert_eq!(switching.pin(), switching.before);
    assert_eq!(
        switching.providers.local.delivered_turns().len(),
        0,
        "the returned endpoint was never used"
    );
    let receipt = switching.switch_receipt().await;
    assert_rejected(&receipt, v1::IssueCode::RevisionConflict);
    drop(runtime);
    switching.host.daemon.shutdown();
}
