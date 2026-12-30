//! An approved route held because its Local /v1 account lost its endpoint, and what a start that brings it back does.

use std::time::Duration;

use akort_daemon::harness::hibernation::Hibernator;
use akort_daemon::harness::memory::FakeSampler;
use akort_daemon::harness::pool::{
    FakeAdapter, FakeCall, RuntimeClass, RuntimeTable, TurnAttempt, TurnObserver, TurnOutcome,
};
use akort_daemon::harness::runner::PoolRunner;
use akort_daemon::harness::session_store as store;
use akort_daemon::harness::settle::SettlementBridge;
use akort_daemon::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_daemon::process::ProcfsHost;
use akort_daemon::routing::accounts::recover_moves_async;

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
        let pin = |state: &akort_daemon::state::DaemonState| state.get::<v1::Pin>(&child).cloned();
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
        _state: &akort_daemon::state::DaemonState,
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
            .map_err(|_| akort_daemon::error::issue(v1::IssueCode::Unsupported))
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
    let turn = store::write(&host.daemon, move |tx| Ok(store::turn_fence(tx, &id))).await;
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

/// The steps of akortd's boot in its order: move recovery, the flags, the sessions, then the outbox worker.
#[tokio::test]
async fn at_boot_the_earlier_message_settles_before_the_held_route_starts_once() {
    const EARLIER: &str = "the earlier message";
    const LATER: &str = "the message for the new route";
    let providers = Providers::new();
    let host = Host::new("route-held-boot");
    let key = account_secret_ref(SecretScheme::Vault, "local_v1", ACCOUNT);
    host.add(GPU, Some(key)).await;
    let flag = flags(FLAG);
    host.start_with(&flag).await;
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
    host.start_with(&Flags::new()).await;
    // The returning flag stales the approval; without the gate the route needs none and may start by itself.
    gate_local_model(&host, false).await;
    assert!(is_parked(&host, &agent));
    assert_eq!(started(&host, &agent), 1);

    drop(runtime);
    let Host { daemon, dir } = host;
    common::shutdown(daemon);
    let daemon = common::open_seeded(&dir, common::clock());
    let host = Host { daemon, dir };
    let recovered = recover_moves_async(&host.daemon).await;
    assert_eq!(recovered.expect("move recovery"), 0);
    host.start_with(&flag).await;
    assert_eq!(host.stored().0.as_deref(), Some(FLAG));
    assert!(is_parked(&host, &agent), "it waits for the earlier message");
    let runtime = Runtime::new(&host, &providers);
    let booted = runtime.hibernator.reconcile_on_boot().await;
    booted.expect("sessions reconciled");
    let calls = providers.claude.calls();
    let reattached = calls
        .iter()
        .any(|call| matches!(call, FakeCall::Reattach { .. }));
    assert!(reattached, "{calls:?}");
    assert!(is_parked(&host, &agent));
    assert_eq!(
        providers.delivered(""),
        (0, 0),
        "boot delivers nothing itself"
    );

    let earlier = || providers.delivered(EARLIER) == (1, 0);
    runtime
        .work_until(&agent, false, "the earlier message arrives", earlier)
        .await;
    runtime.drain().await;
    assert!(is_parked(&host, &agent), "its turn still runs");
    assert_eq!(providers.delivered(LATER), (0, 0));
    let pin = || {
        let pin = |state: &akort_daemon::state::DaemonState| state.get::<v1::Pin>(&agent).cloned();
        host.daemon.read(pin).expect("pin")
    };
    assert_eq!(pin(), before);

    let later = || providers.delivered(LATER) == (0, 1);
    runtime
        .work_until(&agent, true, "the held route starts", later)
        .await;
    for _ in 0..3 {
        runtime.finish_turn(&agent).await;
        runtime.drain().await;
    }
    assert!(!is_parked(&host, &agent));
    assert_eq!(pin().account_key, ACCOUNT);
    assert_eq!(pin().generation, before.generation + 1);
    // The handoff to the new route may quote it, so only the host that ran it counts.
    assert_eq!(providers.delivered(EARLIER).0, 1);
    assert_eq!(providers.delivered(LATER), (0, 1));
    assert_eq!(cards(&host, &agent), (1, vec![]), "nobody is asked again");
    drop(runtime);
    host.daemon.shutdown();
}
