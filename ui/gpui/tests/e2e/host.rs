//! A real akortd over a real repository, served on loopback; only the provider is fake.
//!
//! A test plays the provider with [`Host::turn`], [`Host::output`], [`Host::end_turn`] and [`Host::work_off`].

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_harness::hibernation::Hibernator;
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::{OutboxWorker, shutdown_dispatch, spawn_outbox_worker};
use akort_daemon_harness::settle::{Settled, TurnLedger};
use akort_daemon_harness::transcript::Output;
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::error::Rejection;
use akort_daemon_kernel::session::RuntimeClass;
use akort_daemon_kernel::state::AttemptPhase;
use akort_daemon_kernel::storage::Tx;
use akort_daemon_kernel::usage::{CallUsage, UsageSample};
use akort_daemon_plan_engine::plan_engine::pipelining::git::test_support::Repo;
use akort_daemon_plan_engine::plan_engine::verify::VerifyConfig;
use akort_daemon_runtime::daemon::test_support::template;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig, SESSION_TOKEN_FILE};
use akort_daemon_runtime::fixture::{at, ids};
use akort_daemon_runtime::server;
use akort_daemon_supervisor::maintenance::{
    DEFAULT_MAINTENANCE_INTERVAL, boot_pass, spawn_maintenance,
};
use akort_daemon_updater::updater::control::{
    UpdaterOverrideGuard, UpdaterRuntimeOverrides, install_runtime_overrides,
};
use akort_daemon_workspace::harness::workspace::WorkspaceResolver;
use akort_proto::v1;
use akort_providers::pool::{FakeAdapter, TurnAttempt, TurnOutcome, TurnRequest};
use akort_providers::registry::RuntimeTable;
use parking_lot::{Mutex, MutexGuard};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use crate::plan::Member;

/// Bounds every wait; it only ever elapses when a test is about to fail.
pub const LIMIT: Duration = Duration::from_secs(60);
const LOOK_AGAIN: Duration = Duration::from_millis(10);

/// The worktree worker's wake and the drawing of designs are one per process, so tests take turns.
static ONE_HOST: Mutex<()> = Mutex::new(());

/// One run of akortd. It has its own runtime, so that its connections end with it.
struct Process {
    rt: Runtime,
    daemon: Arc<AkortDaemon>,
    hibernator: Arc<Hibernator>,
    ledger: Arc<TurnLedger>,
    outbox: OutboxWorker,
    worktrees: JoinHandle<()>,
    address: SocketAddr,
}

/// What the agents of a mission still do.
enum Work {
    Nothing,
    /// The provider has this agent's turn.
    Turn(String),
    /// The daemon has yet to act.
    Daemon,
}

pub struct Host {
    process: Option<Process>,
    adapter: Arc<FakeAdapter>,
    clock: Arc<ManualClock>,
    pub repo: Repo,
    pub project: String,
    version: Option<UpdaterOverrideGuard>,
    _only: MutexGuard<'static, ()>,
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            process.worktrees.abort();
            process.daemon.shutdown();
            process.rt.shutdown_background();
        }
    }
}

impl Process {
    /// akortd's boot order: sessions, the maintenance boot pass, the outbox worker, the worktree worker, the listener.
    fn start(
        config: DaemonConfig,
        adapter: Arc<FakeAdapter>,
        clock: Arc<ManualClock>,
        workspaces: Arc<WorkspaceResolver>,
        address: SocketAddr,
    ) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let boot = async {
            let daemon = template::open(config).expect("open daemon");
            let ledger = Arc::new(TurnLedger::new(daemon.clone()));
            let registry = RuntimeTable::empty().with(adapter);
            let sampler = Arc::new(FakeSampler::new(10.0));
            let hibernator = Hibernator::new(daemon.clone(), sampler, clock, Arc::new(ProcfsHost))
                .with_registry(&registry)
                .with_launch_specs(workspaces)
                .with_ledger(ledger.clone());
            let hibernator = Arc::new(hibernator);
            hibernator.reconcile_on_boot().await.expect("boot sessions");
            boot_pass(&daemon, &VerifyConfig::default())
                .await
                .expect("boot pass");
            let outbox =
                spawn_outbox_worker(&daemon, &registry, hibernator.clone(), ledger.clone())
                    .expect("the only outbox worker");
            let worktrees = spawn_maintenance(
                daemon.clone(),
                VerifyConfig::default(),
                DEFAULT_MAINTENANCE_INTERVAL,
            );
            let listener = TcpListener::bind(address).await.expect("bind loopback");
            let address = listener.local_addr().expect("address");
            tokio::spawn(server::serve(listener, daemon.clone()));
            (daemon, hibernator, ledger, outbox, worktrees, address)
        };
        let (daemon, hibernator, ledger, outbox, worktrees, address) = rt.block_on(boot);
        Self {
            rt,
            daemon,
            hibernator,
            ledger,
            outbox,
            worktrees,
            address,
        }
    }

    /// Ends in akortd's order and closes every connection.
    fn end(self) {
        let (hibernator, outbox) = (self.hibernator, self.outbox);
        self.rt.block_on(async {
            let now = tokio::time::Instant::now();
            shutdown_dispatch(&hibernator, Some(outbox), now + LIMIT / 4, now + LIMIT / 2).await;
        });
        self.daemon.signal_shutdown();
        let worktrees = self.worktrees;
        self.rt.block_on(async {
            let ended = tokio::time::timeout(LIMIT, worktrees).await;
            ended.expect("the worktree worker stops").expect("no panic");
        });
        self.daemon.shutdown();
        self.rt.shutdown_timeout(LIMIT / 4);
    }
}

impl Host {
    pub fn new() -> Self {
        let only = ONE_HOST.lock();
        let repo = Repo::new();
        let adapter = FakeAdapter::new(ids::HARNESS_CLAUDE, RuntimeClass::PerSessionSubprocess)
            .with_readable_attachments();
        let adapter = Arc::new(adapter);
        let mut host = Self {
            process: None,
            adapter,
            clock: Arc::new(ManualClock::new(at(10, 50))),
            repo,
            project: String::new(),
            version: None,
            _only: only,
        };
        host.start(host.config().with_atlas_seed(), ([127, 0, 0, 1], 0).into());
        host.only_claude_and_no_policies();
        host.project = host.add_project();
        host
    }

    fn state_dir(&self) -> PathBuf {
        self.repo.dir().join("state")
    }

    fn workspaces(&self) -> Arc<WorkspaceResolver> {
        Arc::new(WorkspaceResolver::default().with_state_dir(self.state_dir()))
    }

    fn config(&self) -> DaemonConfig {
        DaemonConfig::new(self.state_dir())
            .with_clock(self.clock.clone())
            .with_account_providers(akort_daemon_harness::test_support::account_port())
            .with_workspaces(self.workspaces())
    }

    fn start(&mut self, config: DaemonConfig, address: SocketAddr) {
        let (adapter, clock) = (self.adapter.clone(), self.clock.clone());
        let process = Process::start(config, adapter, clock, self.workspaces(), address);
        self.process = Some(process);
    }

    /// One provider and no routing policy, so a child runs on its parent's route.
    fn only_claude_and_no_policies(&self) {
        self.change(|tx| {
            let policies: Vec<_> = tx.rows::<v1::FallbackPolicy>().keys().cloned().collect();
            for key in policies {
                tx.remove::<v1::FallbackPolicy>(&key);
            }
            let harnesses: Vec<_> = tx.rows::<v1::Harness>().values().cloned().collect();
            for mut harness in harnesses {
                let connection = if harness.harness_key == ids::HARNESS_CLAUDE {
                    v1::HarnessConnection::Connected
                } else {
                    v1::HarnessConnection::Available
                };
                harness.connection = Some(connection as i32);
                tx.put(harness);
            }
            Ok(())
        });
    }

    fn process(&self) -> &Process {
        self.process.as_ref().expect("a running daemon")
    }

    pub fn daemon(&self) -> &Arc<AkortDaemon> {
        &self.process().daemon
    }

    pub fn wait<T>(&self, work: impl Future<Output = T>) -> T {
        let bounded = async { tokio::time::timeout(LIMIT, work).await };
        let done = self.process().rt.block_on(bounded);
        done.expect("the host answers in time")
    }

    fn change<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> R {
        let done = self.wait(self.daemon().host(body));
        done.expect("host").expect("accepted")
    }

    pub fn endpoint(&self) -> String {
        format!("grpc://{}", self.process().address)
    }

    pub fn token_file(&self) -> PathBuf {
        self.state_dir().join(SESSION_TOKEN_FILE)
    }

    /// The host calls itself `version` from now on; what this process is built as does not matter.
    pub fn report_version(&mut self, version: &str) {
        // A guard that is dropped late would take the new override away again.
        self.version = None;
        let overrides = UpdaterRuntimeOverrides {
            current_version: Some(version.to_owned()),
            ..Default::default()
        };
        self.version = Some(install_runtime_overrides(&self.state_dir(), overrides));
    }

    /// Ends akortd and starts `version` on the same state and address, as an installed update does.
    pub fn update_to(&mut self, version: &str) {
        let old = self.process.take().expect("a running daemon");
        let address = old.address;
        old.end();
        self.report_version(version);
        let next = self.config();
        let next = next.with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL);
        self.start(next, address);
    }

    /// Looks until `probe` answers.
    fn until<T>(&self, what: &str, mut probe: impl FnMut(&AkortDaemon) -> Option<T>) -> T {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(found) = probe(self.daemon()) {
                return found;
            }
            self.check_deadline(deadline, what);
            std::thread::sleep(LOOK_AGAIN);
        }
    }

    fn check_deadline(&self, deadline: Instant, what: &str) {
        let is_early = Instant::now() < deadline;
        assert!(
            is_early,
            "no {what}; not delivered: {:#?}; provider: {:?}",
            self.undelivered(),
            self.adapter.calls()
        );
    }

    /// What the threads say about messages that did not reach the provider, each with its agent.
    fn undelivered(&self) -> Vec<(String, String)> {
        let threads = self.daemon().read(|state| {
            let agents = state.rows::<v1::Agent>().iter();
            let threads = agents.map(|(id, agent)| (id.clone(), agent.thread_id.clone()));
            threads.collect::<Vec<_>>()
        });
        let mut found = Vec::new();
        for (agent, thread) in threads {
            let rows = self.daemon().transcript_rows(&thread).expect("rows");
            let labels = rows.into_iter().filter_map(|item| match item.body {
                Some(v1::transcript_item::Body::Marker(marker)) => Some(marker.label),
                _ => None,
            });
            let refused = labels.filter(|label| label.starts_with("Not delivered"));
            found.extend(refused.map(|label| (agent.clone(), label)));
        }
        found
    }

    /// The first turn the provider got for this agent whose text holds `text`, once there is one.
    pub fn turn(&self, member: &Member, text: &str) -> TurnRequest {
        let what = format!("turn of {} with {text:?}", member.agent);
        self.until(&what, |_| {
            let mut turns = self.adapter.delivered_turns().into_iter();
            turns.find(|turn| turn.thread_id == member.thread && turn.text.contains(text))
        })
    }

    /// The turn that the provider has of `agent`, and its model.
    fn open_turn(&self, agent: &str) -> (TurnAttempt, String) {
        self.until(&format!("accepted turn of {agent}"), |daemon| {
            daemon.read(|state| {
                let active = state.internal.agents.get(agent)?.active_attempt.clone()?;
                let pin = state.get::<v1::Pin>(agent)?;
                let model = pin.route.as_ref()?.model_key.clone();
                let attempt = TurnAttempt {
                    intent_key: active.intent_key,
                    turn_id: active.turn_id,
                    turn_generation: active.turn_generation,
                };
                matches!(active.phase, AttemptPhase::Accepted { .. }).then_some((attempt, model))
            })
        })
    }

    /// The provider streams `output` in the agent's open turn.
    pub fn output(&self, agent: &str, output: Output) {
        let (attempt, _) = self.open_turn(agent);
        self.wait(self.process().ledger.push_output(agent, &attempt, output));
    }

    /// Ends the agent's open turn as completed, with `reply` as its closing text.
    pub fn end_turn(&self, agent: &str, reply: &str) {
        let (attempt, model_key) = self.open_turn(agent);
        let ledger = &self.process().ledger;
        let ticket = ledger.ticket(&attempt.intent_key).expect("a tracked turn");
        let text = Output::Text(reply.to_owned());
        self.wait(ledger.push_output(agent, &attempt, text));
        let call = CallUsage {
            call_key: format!("call-{}", attempt.intent_key),
            model_key,
            ..Default::default()
        };
        let usage = UsageSample {
            call: Some(call),
            ..Default::default()
        };
        ledger.record_usage(agent, &attempt, usage);
        ledger.settled(agent, &attempt, TurnOutcome::Completed);
        assert_eq!(self.wait(ticket.wait()), Some(Settled::Settled), "{agent}");
    }

    /// Ends every turn the mission's agents get, until nothing of it runs or waits to start.
    pub fn work_off(&self, mission: &str) {
        let deadline = Instant::now() + LIMIT;
        loop {
            match self.work_of(mission) {
                Work::Nothing => return,
                Work::Turn(agent) => self.end_turn(&agent, "done"),
                Work::Daemon => std::thread::sleep(LOOK_AGAIN),
            }
            self.check_deadline(deadline, "end of the mission's work");
        }
    }

    /// Read in one transaction, because a turn's end and the wake it causes are written in one.
    fn work_of(&self, mission: &str) -> Work {
        let mission = mission.to_owned();
        self.change(move |tx| {
            let agents = tx.internal_ref().agents.iter();
            let mut found = Work::Nothing;
            for (agent, meta) in agents.filter(|(_, meta)| meta.mission_id == mission) {
                let phase = meta.active_attempt.as_ref().map(|active| &active.phase);
                if matches!(phase, Some(AttemptPhase::Accepted { .. })) {
                    return Ok(Work::Turn(agent.clone()));
                }
                let sql = "SELECT COUNT(*) FROM outbox
                           WHERE target_id = ?1 AND state IN ('pending', 'claimed')";
                let open: i64 = tx
                    .sql
                    .query_row(sql, [agent], |row| row.get(0))
                    .expect("outbox");
                if phase.is_some() || open > 0 || !(meta.turn_settled || meta.explicit_stop) {
                    found = Work::Daemon;
                }
            }
            Ok(found)
        })
    }

    /// Where the agent's newest session runs.
    pub fn folder_of(&self, member: &Member) -> PathBuf {
        let specs = self.adapter.launch_specs().into_iter();
        let mut own = specs.filter(|(key, _)| key.agent_id == member.agent);
        let newest = own.next_back().expect("a launch");
        newest.1.cwd
    }
}
