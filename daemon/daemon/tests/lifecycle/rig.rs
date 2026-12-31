//! A daemon with akortd's outbox and worktree workers over a real repository; only the provider is fake.
//!
//! A test sends commands (the `impl Rig` in `mod.rs`), plays the provider ([`Rig::turn`], [`Rig::end_turn`],
//! [`Rig::work_off`], [`Rig::write`]) and reads what happened ([`Rig::launches`], [`Rig::delivered`],
//! [`Rig::checkout`]). Every wait ends at [`LIMIT`] and then prints the state it saw.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_harness::hibernation::Hibernator;
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::{OutboxWorker, shutdown_dispatch, spawn_outbox_worker};
use akort_daemon_harness::settle::{Settled, TurnLedger};
use akort_daemon_harness::transcript::Output;
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::error::Rejection;
use akort_daemon_kernel::session::{RuntimeClass, SessionHandle, list_for_agent};
use akort_daemon_kernel::state::{AgentCheckout, AgentMeta, AttemptPhase, CheckoutState};
use akort_daemon_kernel::storage::Tx;
use akort_daemon_kernel::usage::{CallUsage, UsageSample};
use akort_daemon_plan_engine::plan_engine::pipelining::git::test_support::Repo;
use akort_daemon_plan_engine::plan_engine::verify::VerifyConfig;
use akort_daemon_runtime::daemon::test_support::template;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::ids;
use akort_daemon_supervisor::maintenance::{
    DEFAULT_MAINTENANCE_INTERVAL, boot_pass, spawn_maintenance,
};
use akort_daemon_workspace::harness::workspace::WorkspaceResolver;
use akort_proto::v1::{self, AgentState};
use akort_providers::pool::{FakeAdapter, LaunchSpec, TurnAttempt, TurnOutcome, TurnRequest};
use akort_providers::registry::RuntimeTable;
use tokio::sync::{Mutex, MutexGuard};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::Member;
use crate::common::{clock, local, meta};

/// Bounds every wait; it only ever elapses when a test is about to fail.
pub const LIMIT: Duration = Duration::from_secs(60);
const LOOK_AGAIN: Duration = Duration::from_millis(10);

/// The wake of the worktree worker is one per process, so two rigs at once would take each other's.
static ONE_RIG: Mutex<()> = Mutex::const_new(());

/// What one daemon process runs.
struct Running {
    daemon: Arc<AkortDaemon>,
    hibernator: Arc<Hibernator>,
    ledger: Arc<TurnLedger>,
    outbox: OutboxWorker,
    /// `None` while a test holds the worktree worker back.
    worktrees: Option<JoinHandle<()>>,
}

/// What the agents of a mission still do.
enum Work {
    Nothing,
    /// The provider has this agent's turn.
    Turn(String),
    /// The daemon has yet to act.
    Daemon,
}

pub struct Rig {
    running: Option<Running>,
    /// Outlives a [`Rig::reopen`], as the host of a multiplexed provider outlives akortd.
    adapter: Arc<FakeAdapter>,
    clock: Arc<ManualClock>,
    pub repo: Repo,
    /// The project of [`Rig::isolated_mission`].
    pub project: String,
    project_head: String,
    _only: MutexGuard<'static, ()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            if let Some(worker) = running.worktrees {
                worker.abort();
            }
            running.daemon.shutdown();
        }
    }
}

impl Rig {
    /// The project is a whole repository, bound to it.
    pub async fn new(class: RuntimeClass) -> Self {
        Self::with_project(class, None).await
    }

    /// The project is a committed subfolder of its repository.
    pub async fn in_subfolder(class: RuntimeClass, subfolder: &str) -> Self {
        Self::with_project(class, Some(subfolder)).await
    }

    async fn with_project(class: RuntimeClass, subfolder: Option<&str>) -> Self {
        let only = ONE_RIG.lock().await;
        let repo = Repo::new();
        let main = repo.main().to_owned();
        let folder = match subfolder {
            Some(subfolder) => {
                let index = format!("{subfolder}/index.txt");
                repo.commit(&main, &[(index.as_str(), "index\n")]);
                main.join(subfolder)
            }
            None => main.clone(),
        };
        let mut rig = Self {
            running: None,
            adapter: Arc::new(FakeAdapter::new(ids::HARNESS_CLAUDE, class)),
            clock: clock(),
            project_head: repo.tip("HEAD"),
            repo,
            project: String::new(),
            _only: only,
        };
        rig.start(rig.config().with_atlas_seed()).await;
        rig.only_claude_and_no_policies().await;
        rig.project = rig.add_project("lifecycle", &[&folder]).await;
        if subfolder.is_none() {
            rig.submit(v1::SetProjectRepoRequest {
                meta: meta(local(), 0),
                project_id: rig.project.clone(),
                repo_root: main.to_str().expect("utf8").to_owned(),
            })
            .await;
        }
        rig
    }

    fn config(&self) -> DaemonConfig {
        DaemonConfig::new(self.repo.dir().join("state"))
            .with_clock(self.clock.clone())
            .with_account_providers(akort_daemon_harness::test_support::account_port())
            .with_workspaces(self.workspaces())
    }

    fn workspaces(&self) -> Arc<WorkspaceResolver> {
        let state_dir = self.repo.dir().join("state");
        Arc::new(WorkspaceResolver::default().with_state_dir(state_dir))
    }

    /// akortd's boot order: sessions, the maintenance boot pass, the outbox worker, the worktree worker.
    async fn start(&mut self, config: DaemonConfig) {
        let daemon = template::open(config).expect("open daemon");
        let ledger = Arc::new(TurnLedger::new(daemon.clone()));
        let registry = RuntimeTable::empty().with(self.adapter.clone());
        let hibernator = Arc::new(
            Hibernator::new(
                daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                self.clock.clone(),
                Arc::new(ProcfsHost),
            )
            .with_registry(&registry)
            .with_launch_specs(self.workspaces())
            .with_ledger(ledger.clone()),
        );
        hibernator.reconcile_on_boot().await.expect("boot sessions");
        boot_pass(&daemon, &VerifyConfig::default())
            .await
            .expect("boot pass");
        let outbox = spawn_outbox_worker(&daemon, &registry, hibernator.clone(), ledger.clone())
            .expect("the only outbox worker");
        self.running = Some(Running {
            daemon,
            hibernator,
            ledger,
            outbox,
            worktrees: None,
        });
        self.resume_worktrees();
    }

    /// One provider and no routing policy, so a child runs on its parent's route.
    async fn only_claude_and_no_policies(&self) {
        self.host(|tx| {
            let policies: Vec<_> = tx.rows::<v1::FallbackPolicy>().keys().cloned().collect();
            for key in policies {
                tx.remove::<v1::FallbackPolicy>(&key);
            }
            let harnesses: Vec<_> = tx.rows::<v1::Harness>().values().cloned().collect();
            for mut harness in harnesses {
                let connection = match harness.harness_key == ids::HARNESS_CLAUDE {
                    true => v1::HarnessConnection::Connected,
                    false => v1::HarnessConnection::Available,
                };
                harness.connection = Some(connection as i32);
                tx.put(harness);
            }
            Ok(())
        })
        .await;
    }

    fn running(&self) -> &Running {
        self.running.as_ref().expect("a running daemon")
    }

    pub fn daemon(&self) -> &Arc<AkortDaemon> {
        &self.running().daemon
    }

    async fn host<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> R {
        let done = self.daemon().host(body).await;
        done.expect("host").expect("accepted")
    }

    /// Ends the daemon process in akortd's order and starts the next one on the same state folder.
    pub async fn reopen(&mut self) {
        let running = self.running.take().expect("a running daemon");
        let now = Instant::now();
        let (deadline, late) = (now + LIMIT / 4, now + LIMIT / 2);
        shutdown_dispatch(&running.hibernator, Some(running.outbox), deadline, late).await;
        running.daemon.signal_shutdown();
        if let Some(worker) = running.worktrees {
            let ended = tokio::time::timeout(LIMIT, worker).await;
            ended.expect("the worktree worker stops").expect("no panic");
        }
        running.daemon.shutdown();
        let next = self
            .config()
            .with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL);
        self.start(next).await;
    }

    /// Holds the worktree worker back, so that checkouts stay as the commands left them.
    pub async fn pause_worktrees(&mut self) {
        let running = self.running.as_mut().expect("a running daemon");
        let worker = running.worktrees.take().expect("a running worktree worker");
        worker.abort();
        let error = worker.await.expect_err("it only ends when it is stopped");
        assert!(error.is_cancelled(), "{error}");
    }

    /// Starts the worktree worker; it first handles whatever is due.
    pub fn resume_worktrees(&mut self) {
        let running = self.running.as_mut().expect("a running daemon");
        assert!(running.worktrees.is_none(), "the worker already runs");
        // The production interval, so that a wake nobody sends shows as a wait that ends at its limit.
        running.worktrees = Some(spawn_maintenance(
            running.daemon.clone(),
            VerifyConfig::default(),
            DEFAULT_MAINTENANCE_INTERVAL,
        ));
    }

    /// Looks until `probe` answers.
    pub async fn until<T>(
        &self,
        what: &str,
        mut probe: impl FnMut(&AkortDaemon) -> Option<T>,
    ) -> T {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(found) = probe(self.daemon()) {
                return found;
            }
            self.check_deadline(deadline, what);
            tokio::time::sleep(LOOK_AGAIN).await;
        }
    }

    fn check_deadline(&self, deadline: Instant, what: &str) {
        let left = Instant::now() < deadline;
        assert!(left, "waited for {what}, but found:\n{}", self.describe());
    }

    /// Waits until the outbox worker has looked at everything pending; it only looks again while something is blocked.
    pub async fn outbox_looked(&self) {
        // The first signal may be left over from before this call; the second one cannot be.
        for _ in 0..2 {
            let parked = self.daemon().outbox_worker_parked();
            let looked = tokio::time::timeout(LIMIT, parked).await;
            assert!(looked.is_ok(), "the outbox rests:\n{}", self.describe());
        }
    }

    pub async fn state(&self, member: &Member, state: AgentState) {
        let what = format!("{} to be {state:?}", member.agent);
        self.until(&what, |daemon| {
            let agent = daemon.read(|s| s.get::<v1::Agent>(&member.agent).cloned());
            (agent?.state == Some(state as i32)).then_some(())
        })
        .await;
    }

    /// The first turn the provider got for this agent whose text holds `text`, once there is one.
    pub async fn turn(&self, member: &Member, text: &str) -> TurnRequest {
        let what = format!("a turn of {} with {text:?}", member.agent);
        self.until(&what, |_| {
            let mut turns = self.adapter.delivered_turns().into_iter();
            turns.find(|turn| turn.thread_id == member.thread && turn.text.contains(text))
        })
        .await
    }

    /// Ends the agent's current turn as completed, once the provider has it, with `reply` as its closing text.
    pub async fn end_turn(&self, agent: &str, reply: &str) {
        let what = format!("an accepted turn of {agent}");
        let (attempt, model_key) = self
            .until(&what, |daemon| {
                daemon.read(|state| {
                    let active = state.internal.agents.get(agent)?.active_attempt.clone()?;
                    let pin = state.get::<v1::Pin>(agent)?;
                    let model = pin.route.as_ref()?.model_key.clone();
                    let accepted = matches!(active.phase, AttemptPhase::Accepted { .. });
                    accepted.then_some((active, model))
                })
            })
            .await;
        let attempt = TurnAttempt {
            intent_key: attempt.intent_key,
            turn_id: attempt.turn_id,
            turn_generation: attempt.turn_generation,
        };
        let ledger = &self.running().ledger;
        let ticket = ledger.ticket(&attempt.intent_key).expect("a tracked turn");
        let output = Output::Text(reply.to_owned());
        ledger.push_output(agent, &attempt, output).await;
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
        let settled = tokio::time::timeout(LIMIT, ticket.wait()).await;
        let done = Ok(Some(Settled::Settled));
        assert_eq!(settled, done, "{agent}:\n{}", self.describe());
    }

    /// Ends every turn the mission's agents get, until nothing of it runs or waits to start.
    pub async fn work_off(&self, mission: &str) {
        let deadline = Instant::now() + LIMIT;
        loop {
            match self.work_of(mission).await {
                Work::Nothing => return,
                Work::Turn(agent) => self.end_turn(&agent, "done").await,
                Work::Daemon => tokio::time::sleep(LOOK_AGAIN).await,
            }
            self.check_deadline(deadline, "the mission to have nothing left to do");
        }
    }

    /// Read in one transaction, because a turn's end and the wake it causes are written in one.
    async fn work_of(&self, mission: &str) -> Work {
        let mission = mission.to_owned();
        self.host(move |tx| {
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
        .await
    }

    /// What every launch of the agent was started with, in order.
    pub fn launches(&self, member: &Member) -> Vec<LaunchSpec> {
        let specs = self.adapter.launch_specs();
        specs
            .into_iter()
            .filter(|(key, _)| key.agent_id == member.agent)
            .map(|(_, spec)| spec)
            .collect()
    }

    /// What the agent's newest session was started with.
    pub fn launch(&self, member: &Member) -> LaunchSpec {
        self.launches(member).pop().expect("a launch")
    }

    /// Writes a file where the agent's newest session runs; that folder has to be there.
    pub fn write(&self, member: &Member, file: &str, text: &str) {
        std::fs::write(self.launch(member).cwd.join(file), text).expect("write in the folder");
    }

    /// The texts of the turns the provider accepted for this agent, in order.
    pub fn delivered(&self, member: &Member) -> Vec<String> {
        let turns = self.adapter.delivered_turns().into_iter();
        turns
            .filter(|turn| turn.thread_id == member.thread)
            .map(|turn| turn.text)
            .collect()
    }

    /// How many of the agent's turns held `text`.
    pub fn times_told(&self, member: &Member, text: &str) -> usize {
        let told = self.delivered(member);
        told.iter().filter(|turn| turn.contains(text)).count()
    }

    pub fn agent_row(&self, agent: &str) -> v1::Agent {
        let row = self.daemon().read(|s| s.get::<v1::Agent>(agent).cloned());
        row.expect("agent row")
    }

    pub fn meta_of(&self, agent: &str) -> AgentMeta {
        self.daemon()
            .read(|state| state.internal.agents[agent].clone())
    }

    /// The agent's own checkout, not one it shares.
    pub fn checkout(&self, member: &Member) -> AgentCheckout {
        let own = self.meta_of(&member.agent).checkout;
        own.expect("a checkout of its own")
    }

    pub fn assert_checkout(&self, member: &Member, state: CheckoutState) -> AgentCheckout {
        let checkout = self.checkout(member);
        assert_eq!(checkout.state, state, "{checkout:?}");
        checkout
    }

    /// Where the worker puts the agent's own worktree, whether or not it is there yet.
    pub fn worktree_path(&self, member: &Member) -> PathBuf {
        let beside_state = self.repo.dir().join("state-worktrees");
        beside_state.join(&self.project).join(&member.agent)
    }

    /// The agent's session with the highest generation.
    pub async fn session(&self, member: &Member) -> SessionHandle {
        let agent = member.agent.clone();
        let read = self
            .daemon()
            .query_ledger(move |sql| Ok(list_for_agent(sql, &agent)))
            .await;
        let sessions = read.expect("read").expect("sessions");
        let newest = sessions.into_iter().max_by_key(|it| it.session_gen);
        newest.expect("a session")
    }

    /// The project's folder is as the rig made it, and no agent was ever started in it.
    pub fn assert_project_untouched(&self) {
        let main = self.repo.main();
        assert_eq!(self.repo.git(main, &["status", "--porcelain"]), "");
        assert_eq!(self.repo.tip("HEAD"), self.project_head);
        let head = self.repo.git(main, &["symbolic-ref", "--short", "HEAD"]);
        assert_eq!(head, "main");
        for (key, spec) in self.adapter.launch_specs() {
            let agent = key.agent_id;
            assert!(!spec.cwd.starts_with(main), "{agent} ran in {:?}", spec.cwd);
        }
    }

    /// The agents of the rig's project and every unfinished outbox row, for a wait that failed.
    fn describe(&self) -> String {
        let mut lines = self.daemon().read(|state| {
            let ours = |meta: &AgentMeta| {
                let mission = state.get::<v1::Mission>(&meta.mission_id);
                mission.is_some_and(|mission| mission.project_id == self.project)
            };
            let agents = state.internal.agents.iter();
            let lines = agents.filter(|(_, meta)| ours(meta)).map(|(id, meta)| {
                let row = state.get::<v1::Agent>(id).cloned().unwrap_or_default();
                format!("{id} {:?} {meta:?}", row.state())
            });
            lines.collect::<Vec<_>>()
        });
        let ledger = rusqlite::Connection::open_with_flags(
            self.daemon().database_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open ledger");
        let sql = "SELECT intent_key || ' ' || state FROM outbox WHERE state != 'done'";
        let mut open = ledger.prepare(sql).expect("prepare");
        let rows = open.query_map([], |row| row.get(0)).expect("outbox");
        lines.extend(rows.map(|row| row.expect("row")));
        lines.push(format!("provider: {:?}", self.adapter.calls()));
        lines.join("\n")
    }
}
