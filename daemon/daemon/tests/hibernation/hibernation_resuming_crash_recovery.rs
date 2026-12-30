//! Daemon crashes injected at each real `resuming` boundary, then a reopen (docs/architecture/07).

use std::sync::Arc;

use crate::common;
use akort_daemon_containment::daemon::instance::DaemonInstance;
use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_harness::hibernation::{Hibernator, Reconciled, ResumeStep, WakeOutcome};
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::session::{
    Admission, HandleState, HoldReason, LaunchMarker, PoolError, Prepared, RuntimeClass,
    SessionBinding, SessionHandle, SessionKey, SessionLaunch,
};
use akort_daemon_kernel::state::DaemonState;
use akort_daemon_mission::harness::session_store as store;
use akort_daemon_runtime::bound;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_proto::v1;
use akort_providers::pool::{
    FakeAdapter, FakeCall, LaunchSpec, ReattachRefused, Reattached, RuntimeAdapter,
    TerminateOutcome,
};
use common::TestDir;

/// A running child standing in for another daemon process; it exits once its stdin closes.
#[cfg(target_os = "linux")]
fn spawn_process() -> (std::process::Child, DaemonInstance) {
    let child = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn stand-in daemon process");
    let instance = DaemonInstance::of(child.id()).expect("procfs identity of the child");
    (child, instance)
}

/// The identity of a daemon process that has verifiably exited.
#[cfg(target_os = "linux")]
fn exited_process() -> DaemonInstance {
    let (mut child, instance) = spawn_process();
    drop(child.stdin.take());
    child.wait().expect("stand-in daemon exits");
    instance
}

/// Where the injected crash lands in a real `hibernated → resuming → warm` wake.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Boundary {
    /// After the `pre_spawn` reservation commits, before `spawning`.
    PreSpawn,
    /// Inside adapter dispatch, after `spawning` commits.
    Spawning,
    /// After the provider accepted the session RPC, before its launch is recorded.
    Accepted,
    /// After the launch identity is persisted, before `warm` commits.
    Launched,
}

/// Crash-injecting adapter: panics before or after the provider accepts, or resumes into a scripted launch echoing the binding.
struct Crashing {
    inner: Arc<FakeAdapter>,
    boundary: Boundary,
    resume_with: Option<SessionLaunch>,
}

impl RuntimeAdapter for Crashing {
    fn adapter_key(&self) -> &'static str {
        self.inner.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.inner.runtime_class()
    }

    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        self.inner.prepare(key, spec)
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.inner.spawn(key, spec, binding)
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            assert_ne!(
                self.boundary,
                Boundary::Spawning,
                "injected crash during dispatch"
            );
            let launched = match &self.resume_with {
                Some(launch) => Ok(SessionLaunch {
                    session_bind_token: binding.session_bind_token.clone(),
                    control_channel_uri: binding.control_channel_uri.clone(),
                    ..launch.clone()
                }),
                None => {
                    self.inner
                        .resume(key, spec, external_session_id, binding)
                        .await
                }
            };
            assert_ne!(
                self.boundary,
                Boundary::Accepted,
                "injected crash after the provider accepted"
            );
            launched
        })
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        self.inner.reattach(key, binding)
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        self.inner.terminate(launch)
    }
}

struct Env {
    dir: TestDir,
    clock: Arc<ManualClock>,
}

impl Env {
    fn new(label: &str) -> Self {
        Self {
            dir: TestDir::new(label),
            clock: common::clock(),
        }
    }

    fn open(&self) -> Arc<AkortDaemon> {
        akort_daemon_runtime::daemon::test_support::template::open(
            DaemonConfig::new(self.dir.path()).with_clock(self.clock.clone()),
        )
        .expect("open daemon")
    }

    /// Opens the daemon as if it ran in `process` rather than this test process.
    fn open_as(&self, process: DaemonInstance) -> Arc<AkortDaemon> {
        AkortDaemon::open(
            DaemonConfig::new(self.dir.path())
                .with_clock(self.clock.clone())
                .with_process(process),
        )
        .expect("open daemon")
    }

    fn hibernator(
        &self,
        daemon: &Arc<AkortDaemon>,
        adapter: Arc<dyn RuntimeAdapter>,
    ) -> Hibernator {
        Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            self.clock.clone(),
            Arc::new(ProcfsHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter(adapter.adapter_key(), adapter)
    }

    /// Hibernates a live session, parks a wake, crashes a real wake at `boundary`, then reopens the daemon.
    async fn crash_at(
        &self,
        session: &SessionKey,
        first: Arc<FakeAdapter>,
        boundary: Boundary,
        resume_with: Option<SessionLaunch>,
    ) -> Arc<AkortDaemon> {
        let daemon = self.open();
        let (agent_id, pinned) = (session.agent_id.clone(), session.clone());
        bound::harness::write(&daemon, move |tx| {
            let agent = v1::Agent {
                r#ref: Some(tx.make_ref("agents", &agent_id, 1)),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            };
            tx.put(agent);
            store::put_live_pin(tx, &pinned);
            Ok(())
        })
        .await
        .expect("seed agent");
        let spec = LaunchSpec::default();
        let binding = SessionBinding::fresh(first.prepare(session, &spec).await.expect("prepare"));
        let launch = first
            .spawn(session, &spec, &binding)
            .await
            .expect("first launch");
        let key = session.clone();
        bound::harness::write(&daemon, move |tx| store::create_warm(tx, &key, &launch, 0))
            .await
            .expect("warm");
        self.hibernator(&daemon, first.clone())
            .hibernate(session)
            .await
            .expect("hibernate");

        let crashing = Arc::new(Crashing {
            inner: first,
            boundary,
            resume_with,
        });
        let crash_step = match boundary {
            Boundary::PreSpawn => Some(ResumeStep::Reserved),
            Boundary::Spawning | Boundary::Accepted => None,
            Boundary::Launched => Some(ResumeStep::LaunchRecorded),
        };
        let hibernator = Arc::new(
            self.hibernator(&daemon, crashing)
                .with_resume_hook(Arc::new(move |step| {
                    assert_ne!(Some(step), crash_step, "injected crash at {step:?}")
                })),
        );
        let target = session.clone();
        let crashed = tokio::spawn(async move { hibernator.wake(&target).await }).await;
        assert!(
            crashed.as_ref().is_err_and(|error| error.is_panic()),
            "the wake must crash at {boundary:?}: {crashed:?}"
        );
        common::shutdown(daemon);
        self.open()
    }
}

/// A fixed spec, standing in for akortd's workspace resolver.
struct TestSpecs;

impl LaunchSpecSource for TestSpecs {
    fn launch_spec(
        &self,
        _state: &DaemonState,
        _key: &SessionKey,
    ) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec {
            cwd: std::env::temp_dir(),
            ..LaunchSpec::default()
        })
    }
}

fn test_specs() -> Arc<dyn LaunchSpecSource> {
    Arc::new(TestSpecs)
}

fn key(agent: &str, harness: &str) -> SessionKey {
    SessionKey {
        agent_id: agent.into(),
        harness_key: harness.into(),
        provider_key: "anthropic".into(),
        account_key: "acct".into(),
    }
}

async fn get(daemon: &AkortDaemon, key: &SessionKey) -> SessionHandle {
    let key = key.clone();
    daemon
        .query_ledger(move |sql| Ok(store::load(sql, &key)))
        .await
        .expect("read")
        .expect("load")
        .expect("handle exists")
}

async fn admission(daemon: &AkortDaemon, agent: &str) -> Admission {
    let agent = agent.to_owned();
    bound::harness::write(daemon, move |tx| Ok(store::admission(tx, &agent)))
        .await
        .expect("admission")
}

fn launches(adapter: &FakeAdapter) -> usize {
    adapter
        .calls()
        .iter()
        .filter(|call| matches!(call, FakeCall::Spawn(_) | FakeCall::Resume { .. }))
        .count()
}

fn codex() -> Arc<FakeAdapter> {
    Arc::new(FakeAdapter::new("codex", RuntimeClass::Multiplexed))
}

fn claude() -> Arc<FakeAdapter> {
    Arc::new(FakeAdapter::new(
        "claude",
        RuntimeClass::PerSessionSubprocess,
    ))
}

/// Case 1 harness: a reconnectable host crashed after its launch identity was persisted.
async fn reboot_with_control_channel(
    label: &str,
    script: impl FnOnce(&SessionLaunch, i64) -> Result<Reattached, ReattachRefused>,
) -> (Vec<(SessionKey, Reconciled)>, SessionHandle, SessionLaunch) {
    let env = Env::new(label);
    let session = key("a1", "codex");
    let daemon = env
        .crash_at(&session, codex(), Boundary::Launched, None)
        .await;
    let persisted = get(&daemon, &session).await;
    assert_eq!(
        (persisted.state, persisted.launch_marker),
        (HandleState::Resuming, LaunchMarker::Spawning)
    );
    let launch = store::launch_of(&persisted, None);
    assert!(launch.control_channel_uri.is_some() && !launch.session_bind_token.is_empty());
    let adapter = codex();
    adapter.script_reattach(script(&launch, persisted.session_gen));
    let outcomes = env
        .hibernator(&daemon, adapter.clone())
        .reconcile_on_boot()
        .await
        .unwrap();
    assert_eq!(
        adapter.calls(),
        Vec::new(),
        "boot is read-only for a non-warm row: no reattach (a reconnect may resume the provider thread), no launch"
    );
    (outcomes, get(&daemon, &session).await, launch)
}

/// Boot read-only rule: even a reattach the host would verify is never attempted; the Owner's cold pass owns it.
#[tokio::test]
async fn resuming_with_control_channel_is_held_for_the_owner_never_adopted_at_boot() {
    let (outcomes, handle, launch) =
        reboot_with_control_channel("resume-reattach", |launch, session_gen| {
            Ok(Reattached {
                launch: launch.clone(),
                session_gen,
            })
        })
        .await;
    assert_eq!(
        outcomes,
        vec![(key("a1", "codex"), Reconciled::RecoveryHold)]
    );
    assert_eq!(handle.state, HandleState::RecoveryHold);
    assert_eq!(
        store::launch_of(&handle, None).session_bind_token,
        launch.session_bind_token,
        "the hold keeps the recorded binding for the Owner's proof"
    );
}

#[tokio::test]
async fn resuming_reattach_refused_or_for_another_generation_is_never_adopted() {
    let (outcomes, handle, _) =
        reboot_with_control_channel("resume-refused", |_, _| Err(ReattachRefused::Mismatch)).await;
    assert_eq!(
        outcomes,
        vec![(key("a1", "codex"), Reconciled::RecoveryHold)]
    );
    assert_eq!(handle.state, HandleState::RecoveryHold);

    let (outcomes, handle, _) =
        reboot_with_control_channel("resume-stale-gen", |launch, session_gen| {
            Ok(Reattached {
                launch: launch.clone(),
                session_gen: session_gen + 1,
            })
        })
        .await;
    assert_eq!(
        outcomes,
        vec![(key("a1", "codex"), Reconciled::RecoveryHold)]
    );
    assert_eq!(handle.state, HandleState::RecoveryHold);
}

/// Boot read-only rule: boot only reverts the unstarted reservation; the launch happens on the post-boot dispatch wake.
#[tokio::test]
async fn resuming_pre_spawn_with_no_live_process_reverts_at_boot_and_relaunches_after_it() {
    let env = Env::new("resume-prespawn");
    let session = key("a1", "claude");
    let daemon = env
        .crash_at(&session, claude(), Boundary::PreSpawn, None)
        .await;
    let crashed = get(&daemon, &session).await;
    assert_eq!(
        (crashed.state, crashed.launch_marker),
        (HandleState::Resuming, LaunchMarker::PreSpawn)
    );
    assert!(!crashed.is_retry_attempt());
    let process_id = store::session_process_id(&session);
    assert!(daemon.read(|s| s.get::<v1::OwnedProcess>(&process_id).is_none()));

    let adapter = claude();
    let hibernator = env.hibernator(&daemon, adapter.clone());
    let outcomes = hibernator.reconcile_on_boot().await.unwrap();
    assert_eq!(
        outcomes,
        vec![(session.clone(), Reconciled::LaunchReverted)]
    );
    assert_eq!(get(&daemon, &session).await.state, HandleState::Hibernated);
    assert_eq!(launches(&adapter), 0, "boot launches nothing");
    assert!(
        matches!(
            hibernator.wake(&session).await,
            Ok(WakeOutcome::Resumed { session_gen, .. }) if session_gen == crashed.session_gen + 1
        ),
        "the post-boot dispatch wake relaunches it"
    );
    let handle = get(&daemon, &session).await;
    assert_eq!(
        (handle.state, handle.launch_marker),
        (HandleState::Warm, LaunchMarker::Running)
    );
    assert_eq!(
        launches(&adapter),
        1,
        "exactly one launch: {:?}",
        adapter.calls()
    );
    assert_eq!(adapter.live_sessions(&session), 1);
    assert_eq!(admission(&daemon, "a1").await, Admission::Admit);
    assert_eq!(
        hibernator.reconcile_on_boot().await.unwrap(),
        vec![(session.clone(), Reconciled::WarmReleased)],
        "a later boot finds the retried process gone and never relaunches it"
    );
    assert_eq!(launches(&adapter), 1);
}

#[tokio::test]
async fn resuming_pre_spawn_retry_that_fails_holds_instead_of_looping() {
    let env = Env::new("resume-prespawn-fail");
    let session = key("a1", "claude");
    let daemon = env
        .crash_at(&session, claude(), Boundary::PreSpawn, None)
        .await;
    let adapter = claude();
    adapter.fail_next_launch(PoolError::Launch("boom".into()));
    let hibernator = env.hibernator(&daemon, adapter.clone());

    let outcomes = hibernator.reconcile_on_boot().await.unwrap();
    assert_eq!(
        outcomes,
        vec![(session.clone(), Reconciled::LaunchReverted)]
    );
    assert_eq!(
        launches(&adapter),
        0,
        "boot read-only: the relaunch waits for dispatch"
    );
    assert!(
        hibernator.wake(&session).await.is_err(),
        "the ambiguous launch fails"
    );
    assert_eq!(
        get(&daemon, &session).await.state,
        HandleState::RecoveryHold
    );
    assert_eq!(adapter.live_sessions(&session), 0);
    assert_eq!(launches(&adapter), 1, "one relaunch, no more");
    assert_eq!(
        hibernator.reconcile_on_boot().await.unwrap(),
        vec![(session.clone(), Reconciled::RecoveryHold)],
        "an ambiguous launch leaves no exit evidence, so the hold stays"
    );
    assert_eq!(launches(&adapter), 1);
}

#[tokio::test]
async fn resuming_spawning_is_ambiguous_and_enters_recovery_hold_without_spawning() {
    let env = Env::new("resume-spawning");
    let session = key("a1", "claude");
    let daemon = env
        .crash_at(&session, claude(), Boundary::Spawning, None)
        .await;
    let crashed = get(&daemon, &session).await;
    assert_eq!(
        (crashed.state, crashed.launch_marker),
        (HandleState::Resuming, LaunchMarker::Spawning)
    );

    let adapter = claude();
    let hibernator = env.hibernator(&daemon, adapter.clone());
    let outcomes = hibernator.reconcile_on_boot().await.unwrap();
    assert_eq!(outcomes, vec![(session.clone(), Reconciled::RecoveryHold)]);
    assert!(adapter.calls().is_empty(), "{:?}", adapter.calls());
    assert_eq!(
        get(&daemon, &session).await.state,
        HandleState::RecoveryHold
    );
    assert_eq!(
        admission(&daemon, "a1").await,
        Admission::Hold {
            reason: HoldReason::RecoveryHold
        }
    );
    assert_eq!(
        hibernator.wake(&session).await,
        Ok(WakeOutcome::NotWakeable(HandleState::RecoveryHold))
    );
    assert!(adapter.calls().is_empty());
}

#[cfg(target_os = "linux")]
mod orphan {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    use akort_daemon_containment::process::{Liveness, ProcessHost};
    use akort_daemon_kernel::session::process_group_token;

    use super::*;

    struct Orphan(Child);

    impl Drop for Orphan {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Crashes a wake after it persisted a real live process, reboots, and checks the read-only hold.
    async fn reboot_with_live_orphan(
        label: &str,
        harness: &str,
        first: Arc<FakeAdapter>,
        adapter: Arc<FakeAdapter>,
        control_channel_uri: Option<&str>,
    ) -> (Env, Arc<AkortDaemon>, SessionKey) {
        let child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let mut orphan = Orphan(child);
        let start_identity = ProcfsHost::start_identity(pid).expect("start identity");
        let launch = SessionLaunch {
            pid: Some(pid),
            start_identity: Some(start_identity.clone()),
            external_session_id: "fake-session-1".into(),
            control_channel_uri: control_channel_uri.map(str::to_owned),
            session_bind_token: "bind-orphan".into(),
            process_group_token: Some(process_group_token(pid)),
        };
        let env = Env::new(label);
        let session = key("a1", harness);
        let daemon = env
            .crash_at(&session, first, Boundary::Launched, Some(launch))
            .await;
        let process_id = store::session_process_id(&session);
        let recorded = daemon
            .read(|s| s.get::<v1::OwnedProcess>(&process_id).cloned())
            .expect("orphan recorded with its start identity");
        assert_eq!(recorded.start_identity, start_identity);
        assert_eq!(ProcfsHost.inspect(pid, &start_identity), Liveness::Alive);

        let hibernator = env.hibernator(&daemon, adapter.clone());
        let outcomes = hibernator.reconcile_on_boot().await.unwrap();
        assert_eq!(outcomes, vec![(session.clone(), Reconciled::RecoveryHold)]);
        // Boot is read-only (owner decision): the live orphan is held, never signalled.
        assert!(
            orphan.0.try_wait().unwrap().is_none(),
            "boot signalled the orphan"
        );
        assert_eq!(ProcfsHost.inspect(pid, &start_identity), Liveness::Alive);
        assert_eq!(
            get(&daemon, &session).await.state,
            HandleState::RecoveryHold
        );
        assert!(
            daemon.read(|s| s.get::<v1::OwnedProcess>(&process_id).is_some()),
            "identity is kept until a later reconcile proves exit"
        );
        assert_eq!(launches(&adapter), 0, "no duplicate native session");
        assert_eq!(adapter.live_sessions(&session), 0);
        assert_eq!(
            hibernator.wake(&session).await,
            Ok(WakeOutcome::NotWakeable(HandleState::RecoveryHold))
        );
        (env, daemon, session)
    }

    #[tokio::test]
    async fn alive_orphan_without_control_channel_is_held_never_signalled_never_warm() {
        // The orphan exits on its own (dropped by the helper) before the next boot reads its exit.
        let (env, daemon, session) =
            reboot_with_live_orphan("resume-orphan", "claude", claude(), claude(), None).await;
        common::shutdown(daemon);
        let daemon = env.open();
        let adapter = claude();
        let outcomes = env
            .hibernator(&daemon, adapter.clone())
            .reconcile_on_boot()
            .await
            .unwrap();
        assert_eq!(
            outcomes,
            vec![(session.clone(), Reconciled::Released)],
            "the next boot proves exit and releases the hold"
        );
        assert_eq!(get(&daemon, &session).await.state, HandleState::Hibernated);
        let process_id = store::session_process_id(&session);
        assert!(daemon.read(|s| s.get::<v1::OwnedProcess>(&process_id).is_none()));
        assert_eq!(launches(&adapter), 0);
    }
}

/// Wakes a hibernated codex session and crashes after the provider accepted, before `record_launch`.
async fn crash_after_acceptance(
    label: &str,
) -> (Env, Arc<AkortDaemon>, SessionKey, Arc<FakeAdapter>) {
    let env = Env::new(label);
    let session = key("a1", "codex");
    let host = codex();
    let daemon = env
        .crash_at(&session, host.clone(), Boundary::Accepted, None)
        .await;
    (env, daemon, session, host)
}

/// Boot read-only rule: the accepted but unrecorded session is held with its binding for the Owner, not adopted.
#[tokio::test]
async fn fresh_daemon_holds_a_session_accepted_before_its_launch_was_recorded() {
    let (env, daemon, session, host) = crash_after_acceptance("resume-accepted").await;
    let persisted = get(&daemon, &session).await;
    assert_eq!(
        (persisted.state, persisted.launch_marker),
        (HandleState::Resuming, LaunchMarker::Spawning)
    );
    let binding = persisted
        .binding()
        .expect("attempt, token and URI persisted before the RPC");
    assert!(binding.control_channel_uri.is_some());
    assert_eq!(host.live_sessions(&session), 1, "the provider accepted");

    let outcomes = env
        .hibernator(&daemon, host.clone())
        .reconcile_on_boot()
        .await
        .unwrap();
    assert_eq!(outcomes, vec![(session.clone(), Reconciled::RecoveryHold)]);
    let handle = get(&daemon, &session).await;
    assert_eq!(
        (handle.state, handle.session_gen),
        (HandleState::RecoveryHold, binding.session_gen)
    );
    assert_eq!(handle.session_bind_token, Some(binding.session_bind_token));
    assert_eq!(
        launches(&host),
        2,
        "first launch and the accepted resume only"
    );
    assert!(
        !host
            .calls()
            .iter()
            .any(|call| matches!(call, FakeCall::Reattach { .. })),
        "boot never reconnects a non-warm row"
    );
    assert_eq!(host.live_sessions(&session), 1, "boot touched nothing");
}

#[tokio::test]
async fn fresh_daemon_refuses_reattach_when_the_live_binding_does_not_match() {
    let (env, daemon, session, host) = crash_after_acceptance("resume-accepted-mismatch").await;
    let mut tampered = get(&daemon, &session).await;
    tampered.session_bind_token = Some("bind:someone-else".into());
    bound::harness::write(&daemon, move |tx| store::put_handle(tx, &tampered))
        .await
        .unwrap();
    let outcomes = env
        .hibernator(&daemon, host.clone())
        .reconcile_on_boot()
        .await
        .unwrap();
    assert_eq!(outcomes, vec![(session.clone(), Reconciled::RecoveryHold)]);
    assert_eq!(
        get(&daemon, &session).await.state,
        HandleState::RecoveryHold
    );
}

#[tokio::test]
async fn a_shared_host_launch_claiming_a_pid_is_held_and_never_recorded_or_signalled() {
    let env = Env::new("resume-shared-pid");
    let session = key("a1", "codex");
    let daemon = env.open();
    let (agent_id, pinned) = (session.agent_id.clone(), session.clone());
    bound::harness::write(&daemon, move |tx| {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", &agent_id, 1)),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        });
        store::put_live_pin(tx, &pinned);
        let mut row = store::SessionHandle {
            key: pinned.clone(),
            external_session_id: Some("ext".into()),
            state: HandleState::Hibernated,
            process_gen: 1,
            session_gen: 1,
            resume_attempt_id: None,
            launch_marker: LaunchMarker::Idle,
            control_channel_uri: None,
            process_group_token: None,
            session_bind_token: None,
            last_delivered_ordinal: 0,
            last_activity_ms: 0,
            checkpoint_ref: None,
        };
        row.checkpoint_ref = Some("unused".into());
        store::put_handle(tx, &row)
    })
    .await
    .unwrap();
    let host = codex();
    let claims_pid = Arc::new(Crashing {
        inner: host.clone(),
        boundary: Boundary::Launched,
        resume_with: Some(SessionLaunch {
            pid: Some(std::process::id()),
            start_identity: Some("procfs:1".into()),
            external_session_id: "ext".into(),
            control_channel_uri: None,
            session_bind_token: String::new(),
            process_group_token: None,
        }),
    });
    let woke = env.hibernator(&daemon, claims_pid).wake(&session).await;
    assert!(
        matches!(
            woke,
            Err(akort_daemon_harness::hibernation::HibernationError::Pool(
                PoolError::BindingMismatch(_)
            ))
        ),
        "{woke:?}"
    );
    assert_eq!(
        get(&daemon, &session).await.state,
        HandleState::RecoveryHold
    );
    let process_id = store::session_process_id(&session);
    assert!(daemon.read(|s| s.get::<v1::OwnedProcess>(&process_id).is_none()));
    assert!(
        host.calls()
            .iter()
            .all(|call| !matches!(call, FakeCall::Terminate(_))),
        "a rejected launch's identities are never acted on"
    );
}

/// Seeds the live pin and agent of `session` with no session row, as dispatch finds a never-launched agent.
async fn unlaunched(env: &Env, session: &SessionKey) -> Arc<AkortDaemon> {
    let daemon = env.open();
    let (agent_id, pinned) = (session.agent_id.clone(), session.clone());
    bound::harness::write(&daemon, move |tx| {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", &agent_id, 1)),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        });
        store::put_live_pin(tx, &pinned);
        Ok(())
    })
    .await
    .unwrap();
    daemon
}

async fn turn_fence(daemon: &AkortDaemon, agent: &str) -> store::TurnFence {
    let agent = agent.to_owned();
    bound::harness::write(daemon, move |tx| Ok(store::turn_fence(tx, &agent)))
        .await
        .unwrap()
}

#[tokio::test]
async fn launch_fresh_persists_its_binding_before_spawning_and_commits_warm() {
    let env = Env::new("fresh-launch");
    let session = key("a1", "codex");
    let daemon = unlaunched(&env, &session).await;
    let host = codex();
    let probe = Arc::new(Probe {
        inner: host.clone(),
        daemon: daemon.clone(),
        seen: std::sync::Mutex::new(None),
    });
    let hibernator = env.hibernator(&daemon, probe.clone());
    let fence = turn_fence(&daemon, "a1").await;
    let outcome = hibernator.launch_fresh(&session, fence).await.unwrap();
    let WakeOutcome::Resumed {
        launch,
        session_gen,
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!(session_gen, 1);
    let at_spawn = probe.seen.lock().unwrap().clone().expect("row at spawn");
    assert_eq!(
        (at_spawn.state, at_spawn.launch_marker),
        (HandleState::Resuming, LaunchMarker::Spawning)
    );
    assert!(at_spawn.is_fresh_attempt());
    assert_eq!(
        at_spawn.session_bind_token.as_ref(),
        Some(&launch.session_bind_token)
    );
    assert_eq!(at_spawn.control_channel_uri, launch.control_channel_uri);
    let warm = get(&daemon, &session).await;
    assert_eq!(
        (warm.state, warm.launch_marker),
        (HandleState::Warm, LaunchMarker::Running)
    );
    assert_eq!(
        hibernator.launch_fresh(&session, fence).await,
        Err(akort_daemon_harness::hibernation::HibernationError::Store(
            store::StoreError::Exists(session.clone())
        ))
    );
}

/// Crashes `launch_fresh` at `boundary` and reopens the daemon.
async fn crash_fresh(env: &Env, session: &SessionKey, boundary: Boundary) -> Arc<AkortDaemon> {
    let daemon = unlaunched(env, session).await;
    let crashing = Arc::new(Crashing {
        inner: claude(),
        boundary,
        resume_with: None,
    });
    let crash_step = match boundary {
        Boundary::PreSpawn => ResumeStep::Reserved,
        _ => ResumeStep::Spawning,
    };
    let fence = turn_fence(&daemon, &session.agent_id).await;
    let hibernator = Arc::new(env.hibernator(&daemon, crashing).with_resume_hook(Arc::new(
        move |step| assert_ne!(step, crash_step, "injected crash at {step:?}"),
    )));
    let target = session.clone();
    let crashed = tokio::spawn(async move { hibernator.launch_fresh(&target, fence).await }).await;
    assert!(crashed.is_err_and(|error| error.is_panic()));
    common::shutdown(daemon);
    env.open()
}

#[tokio::test]
async fn fresh_launch_crashed_at_pre_spawn_reverts_to_closed_without_launching() {
    let env = Env::new("fresh-prespawn");
    let session = key("a1", "claude");
    let daemon = crash_fresh(&env, &session, Boundary::PreSpawn).await;
    let crashed = get(&daemon, &session).await;
    assert_eq!(
        (crashed.state, crashed.launch_marker),
        (HandleState::Resuming, LaunchMarker::PreSpawn)
    );
    let adapter = claude();
    let outcomes = env
        .hibernator(&daemon, adapter.clone())
        .reconcile_on_boot()
        .await
        .unwrap();
    assert_eq!(
        outcomes,
        vec![(session.clone(), Reconciled::FreshLaunchReverted)]
    );
    assert_eq!(get(&daemon, &session).await.state, HandleState::Closed);
    assert_eq!(launches(&adapter), 0);
    assert_eq!(admission(&daemon, "a1").await, Admission::Admit);
    let fence = turn_fence(&daemon, "a1").await;
    assert!(matches!(
        env.hibernator(&daemon, adapter.clone())
            .launch_fresh(&session, fence)
            .await,
        Ok(WakeOutcome::Resumed { .. })
    ));
    assert_eq!(
        launches(&adapter),
        1,
        "a closed revert relaunches on the next dispatch"
    );
}

#[tokio::test]
async fn fresh_launch_crashed_in_spawning_is_held_for_recovery() {
    let env = Env::new("fresh-spawning");
    let session = key("a1", "claude");
    let daemon = crash_fresh(&env, &session, Boundary::Spawning).await;
    let adapter = claude();
    let outcomes = env
        .hibernator(&daemon, adapter.clone())
        .reconcile_on_boot()
        .await
        .unwrap();
    assert_eq!(outcomes, vec![(session.clone(), Reconciled::RecoveryHold)]);
    assert_eq!(launches(&adapter), 0);
    assert_eq!(
        admission(&daemon, "a1").await,
        Admission::Hold {
            reason: HoldReason::RecoveryHold
        }
    );
}

#[tokio::test]
async fn launch_refused_reverts_a_fresh_launch_and_surfaces_distinctly() {
    let env = Env::new("fresh-refused");
    let session = key("a1", "claude");
    let daemon = unlaunched(&env, &session).await;
    let adapter = claude();
    adapter.fail_next_launch(PoolError::LaunchRefused("ENOENT: claude".into()));
    let fence = turn_fence(&daemon, "a1").await;
    assert_eq!(
        env.hibernator(&daemon, adapter)
            .launch_fresh(&session, fence)
            .await,
        Err(akort_daemon_harness::hibernation::HibernationError::Pool(
            PoolError::LaunchRefused("ENOENT: claude".into())
        ))
    );
    assert_eq!(get(&daemon, &session).await.state, HandleState::Closed);
}

/// Records the persisted handle as the adapter sees it at spawn time.
struct Probe {
    inner: Arc<FakeAdapter>,
    daemon: Arc<AkortDaemon>,
    seen: std::sync::Mutex<Option<SessionHandle>>,
}

impl RuntimeAdapter for Probe {
    fn adapter_key(&self) -> &'static str {
        self.inner.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.inner.runtime_class()
    }

    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        self.inner.prepare(key, spec)
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            *self.seen.lock().unwrap() = Some(get(&self.daemon, key).await);
            self.inner.spawn(key, spec, binding).await
        })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.inner.resume(key, spec, external_session_id, binding)
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        self.inner.reattach(key, binding)
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        self.inner.terminate(launch)
    }
}

/// A warm codex session started by `launch_fresh`, then a daemon restart.
async fn warm_then_restart(
    env: &Env,
    session: &SessionKey,
    host: &Arc<FakeAdapter>,
) -> Arc<AkortDaemon> {
    let daemon = unlaunched(env, session).await;
    let fence = turn_fence(&daemon, &session.agent_id).await;
    assert!(matches!(
        env.hibernator(&daemon, host.clone())
            .launch_fresh(session, fence)
            .await,
        Ok(WakeOutcome::Resumed { .. })
    ));
    common::shutdown(daemon);
    env.open()
}

#[tokio::test]
async fn boot_reattaches_warm_shared_host_sessions_before_any_launch() {
    let env = Env::new("warm-reattach");
    let session = key("a1", "codex");
    let host = codex();
    let daemon = warm_then_restart(&env, &session, &host).await;
    let prepares = host.prepares();
    let outcomes = env
        .hibernator(&daemon, host.clone())
        .reconcile_on_boot()
        .await
        .unwrap();
    assert_eq!(
        outcomes,
        vec![(session.clone(), Reconciled::WarmReattached)]
    );
    assert_eq!(
        host.prepares(),
        prepares,
        "no host was prepared before reattach"
    );
    assert_eq!(launches(&host), 1);
    let handle = get(&daemon, &session).await;
    assert_eq!(handle.state, HandleState::Warm);
    assert!(host.calls().iter().any(|call| matches!(
        call,
        FakeCall::Reattach { binding, .. } if Some(binding) == handle.binding().as_ref()
    )));
}

#[tokio::test]
async fn warm_shared_host_session_the_live_host_does_not_report_is_held_not_respawned() {
    let env = Env::new("warm-unverified");
    let session = key("a1", "codex");
    let daemon = warm_then_restart(&env, &session, &codex()).await;
    let replaced = codex();
    let outcomes = env
        .hibernator(&daemon, replaced.clone())
        .reconcile_on_boot()
        .await
        .unwrap();
    assert_eq!(outcomes, vec![(session.clone(), Reconciled::RecoveryHold)]);
    assert_eq!(
        get(&daemon, &session).await.state,
        HandleState::RecoveryHold
    );
    assert_eq!(launches(&replaced), 0);
    assert_eq!(replaced.prepares(), 0);
}

#[derive(Debug, Clone, PartialEq)]
enum HostEvent {
    Prepare(SessionKey),
    Reattach(SessionKey),
}

/// Records prepare/reattach order: a prepare before a reattach on one account is a second host.
struct Ordered {
    inner: Arc<FakeAdapter>,
    events: std::sync::Mutex<Vec<HostEvent>>,
}

impl RuntimeAdapter for Ordered {
    fn adapter_key(&self) -> &'static str {
        self.inner.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.inner.runtime_class()
    }

    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        self.events
            .lock()
            .unwrap()
            .push(HostEvent::Prepare(key.clone()));
        self.inner.prepare(key, spec)
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.inner.spawn(key, spec, binding)
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.inner.resume(key, spec, external_session_id, binding)
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        self.events
            .lock()
            .unwrap()
            .push(HostEvent::Reattach(key.clone()));
        self.inner.reattach(key, binding)
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        self.inner.terminate(launch)
    }
}

fn resuming_row(
    key: &SessionKey,
    marker: LaunchMarker,
    binding: &SessionBinding,
    external: &str,
) -> SessionHandle {
    SessionHandle {
        key: key.clone(),
        external_session_id: Some(external.into()),
        state: HandleState::Resuming,
        process_gen: 1,
        session_gen: binding.session_gen,
        resume_attempt_id: Some(binding.resume_attempt_id.clone()),
        launch_marker: marker,
        control_channel_uri: binding.control_channel_uri.clone(),
        process_group_token: None,
        session_bind_token: Some(binding.session_bind_token.clone()),
        last_delivered_ordinal: 0,
        last_activity_ms: 0,
        checkpoint_ref: None,
    }
}

/// Boot read-only rule (replaces the reconnect-before-retry ordering): neither row reaches the host at boot.
#[tokio::test]
async fn boot_never_reconnects_or_relaunches_a_resuming_row() {
    let env = Env::new("boot-two-phase");
    let (retry, surviving) = (key("a1", "codex"), key("a2", "codex"));
    let daemon = env.open();
    let host = codex();
    let spec = LaunchSpec::default();
    let live = SessionBinding {
        resume_attempt_id: "attempt-b".into(),
        session_gen: 2,
        ..SessionBinding::fresh(host.prepare(&surviving, &spec).await.unwrap())
    };
    let launched = host.spawn(&surviving, &spec, &live).await.unwrap();
    let unstarted = SessionBinding {
        resume_attempt_id: "attempt-a".into(),
        session_gen: 2,
        control_channel_uri: None,
        ..SessionBinding::fresh(Prepared::default())
    };
    let rows = [
        resuming_row(&retry, LaunchMarker::PreSpawn, &unstarted, "ext-a"),
        resuming_row(
            &surviving,
            LaunchMarker::Spawning,
            &live,
            &launched.external_session_id,
        ),
    ];
    bound::harness::write(&daemon, move |tx| {
        for row in &rows {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &row.key.agent_id, 1)),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            store::put_live_pin(tx, &row.key);
            store::put_handle(tx, row)?;
        }
        Ok(())
    })
    .await
    .unwrap();

    let ordered = Arc::new(Ordered {
        inner: host.clone(),
        events: std::sync::Mutex::new(Vec::new()),
    });
    let outcomes = env
        .hibernator(&daemon, ordered.clone())
        .reconcile_on_boot()
        .await
        .unwrap();
    let events = ordered.events.lock().unwrap().clone();
    assert_eq!(events, Vec::new(), "boot made a provider call");
    assert_eq!(
        outcomes,
        vec![
            (surviving.clone(), Reconciled::RecoveryHold),
            (retry.clone(), Reconciled::LaunchReverted),
        ]
    );
    assert_eq!(
        host.live_sessions(&surviving),
        1,
        "the live session is untouched"
    );
}

#[cfg(target_os = "linux")]
mod live_warm {
    use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};

    use super::*;

    /// A `sleep` reparented away from the test, so a reaper collects it once signalled.
    struct Detached(u32);

    impl Drop for Detached {
        fn drop(&mut self) {
            let _ = std::process::Command::new("kill")
                .args(["-9", &self.0.to_string()])
                .status();
        }
    }

    fn detached_sleep() -> (Detached, u32, String) {
        let output = std::process::Command::new("sh")
            .args(["-c", "sleep 30 >/dev/null 2>&1 & echo $!"])
            .output()
            .expect("spawn detached sleep");
        let pid: u32 = String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let identity = ProcfsHost::start_identity(pid).expect("start identity");
        (Detached(pid), pid, identity)
    }

    /// Boots once with a warm claude row recorded as `pid` under `identity`.
    async fn reconcile_warm_claude(
        label: &str,
        pid: u32,
        identity: &str,
    ) -> (Vec<(SessionKey, Reconciled)>, SessionHandle) {
        let env = Env::new(label);
        let session = key("a1", "claude");
        let daemon = unlaunched(&env, &session).await;
        let launch = SessionLaunch {
            pid: Some(pid),
            start_identity: Some(identity.to_owned()),
            external_session_id: "ext-alive".into(),
            control_channel_uri: None,
            session_bind_token: "bind".into(),
            process_group_token: None,
        };
        let stored = (session.clone(), launch);
        bound::harness::write(&daemon, move |tx| {
            store::create_warm(tx, &stored.0, &stored.1, 0)
        })
        .await
        .unwrap();
        let outcomes = env
            .hibernator(&daemon, claude())
            .reconcile_on_boot()
            .await
            .unwrap();
        (outcomes, get(&daemon, &session).await)
    }

    #[tokio::test]
    async fn boot_holds_a_still_alive_warm_subprocess_without_signalling_it() {
        let (_guard, pid, identity) = detached_sleep();
        assert_eq!(ProcfsHost.inspect(pid, &identity), Liveness::Alive);
        let (outcomes, handle) = reconcile_warm_claude("warm-alive", pid, &identity).await;
        // Boot is read-only (owner decision): a live process is held for the Owner, never signalled.
        assert_eq!(
            outcomes,
            vec![(key("a1", "claude"), Reconciled::RecoveryHold)]
        );
        assert_eq!(ProcfsHost.inspect(pid, &identity), Liveness::Alive);
        assert_eq!(
            (handle.state, handle.external_session_id.as_deref()),
            (HandleState::RecoveryHold, Some("ext-alive"))
        );
    }

    #[tokio::test]
    async fn an_identity_from_another_boot_is_released_without_signalling_the_reused_pid() {
        let (_guard, pid, identity) = detached_sleep();
        let ticks = identity.rsplit_once(':').unwrap().1;
        let previous_boot = format!("procfs:00000000-0000-0000-0000-000000000000:{ticks}");
        let (outcomes, handle) =
            reconcile_warm_claude("warm-other-boot", pid, &previous_boot).await;
        assert_eq!(
            outcomes,
            vec![(key("a1", "claude"), Reconciled::WarmReleased)]
        );
        assert_eq!(handle.state, HandleState::Hibernated);
        assert_eq!(
            ProcfsHost.inspect(pid, &identity),
            Liveness::Alive,
            "the process now holding that pid was never signalled"
        );
    }

    #[tokio::test]
    async fn a_legacy_tick_only_identity_is_held_and_never_signalled() {
        let (_guard, pid, identity) = detached_sleep();
        let ticks = identity.rsplit_once(':').unwrap().1;
        let (outcomes, handle) =
            reconcile_warm_claude("warm-legacy-identity", pid, &format!("procfs:{ticks}")).await;
        assert_eq!(
            outcomes,
            vec![(key("a1", "claude"), Reconciled::RecoveryHold)]
        );
        assert_eq!(handle.state, HandleState::RecoveryHold);
        assert_eq!(ProcfsHost.inspect(pid, &identity), Liveness::Alive);
    }
}

/// L4b: restart retire, its boot completion (H3b #3/#4), seed acks after a crash (#5) and open attempts at boot.
mod retire {
    use super::*;
    use akort_daemon_containment::process::{Liveness, ProcessHost};
    use akort_daemon_harness::hibernation::{RetireOutcome, RetirePlan};
    use akort_daemon_harness::settle::TurnLedger;
    use akort_daemon_kernel::outbox::OUTBOX_KIND_RESTART_AGENT;
    use akort_daemon_kernel::session::{DispatchBlock, TurnFence};
    use akort_daemon_kernel::state::{
        AccountMeta, ActiveAttempt, AttemptKey, AttemptKind, AttemptPhase, RotationIntent,
        RotationState,
    };
    use akort_daemon_mission::harness::session_store::OutboxClaim;
    use akort_daemon_mission::mission::rotation::session_source_tag;
    use akort_daemon_mission::mission::{RestartPhase, RestartRotation};
    use akort_providers::pool::{CancelOutcome, TurnAttempt, TurnOutcome};

    const INTENT: &str = "restart:test";

    struct UnknownHost;
    impl ProcessHost for UnknownHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            Liveness::Unknown
        }
    }

    /// Seeds a Waiting `agent` on turn 1 whose live pin runs a warm gen-1 session with a full binding.
    async fn seed_warm(
        daemon: &Arc<AkortDaemon>,
        adapter: &Arc<FakeAdapter>,
        agent: &str,
    ) -> (SessionKey, SessionLaunch) {
        let session = key(agent, adapter.adapter_key());
        let spec = LaunchSpec::default();
        let binding =
            SessionBinding::fresh(adapter.prepare(&session, &spec).await.expect("prepare"));
        let launch = adapter
            .spawn(&session, &spec, &binding)
            .await
            .expect("launch");
        let (k, l, attempt_id) = (session.clone(), launch.clone(), binding.resume_attempt_id);
        bound::harness::write(daemon, move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", &k.agent_id, 1)),
                thread_id: format!("th-{}", k.agent_id),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            let meta = tx.internal().agents.entry(k.agent_id.clone()).or_default();
            meta.turn_id = "t1".into();
            meta.turn_generation = 1;
            meta.turn_settled = true;
            tx.internal().accounts.insert(
                k.account_key.clone(),
                AccountMeta {
                    codex_thread_totals: [
                        (l.external_session_id.clone(), 900),
                        ("other-thread".to_owned(), 7),
                    ]
                    .into(),
                    ..Default::default()
                },
            );
            store::put_live_pin(tx, &k);
            store::put_handle(
                tx,
                &SessionHandle {
                    key: k.clone(),
                    external_session_id: Some(l.external_session_id.clone()),
                    state: HandleState::Warm,
                    process_gen: 1,
                    session_gen: 1,
                    resume_attempt_id: Some(attempt_id),
                    launch_marker: LaunchMarker::Running,
                    control_channel_uri: l.control_channel_uri.clone(),
                    process_group_token: l.process_group_token.clone(),
                    session_bind_token: Some(l.session_bind_token.clone()),
                    last_delivered_ordinal: 0,
                    last_activity_ms: 0,
                    checkpoint_ref: None,
                },
            )?;
            store::put_session_process(tx, &k, &l, 1);
            Ok(())
        })
        .await
        .expect("seed warm session");
        (session, launch)
    }

    struct Rig {
        env: Env,
        daemon: Arc<AkortDaemon>,
        session: SessionKey,
        launch: SessionLaunch,
        adapter: Arc<FakeAdapter>,
        ledger: Arc<TurnLedger>,
    }

    impl Rig {
        /// A Waiting agent on turn 1 whose live pin runs a warm gen-1 session with a full binding.
        async fn warm(label: &str, adapter: Arc<FakeAdapter>) -> Self {
            Self::warm_as(label, adapter, None).await
        }

        /// [`Self::warm`] with the daemon running as `process` (this test process when `None`).
        async fn warm_as(
            label: &str,
            adapter: Arc<FakeAdapter>,
            process: Option<DaemonInstance>,
        ) -> Self {
            let env = Env::new(label);
            let daemon = match process {
                Some(process) => env.open_as(process),
                None => env.open(),
            };
            let (session, launch) = seed_warm(&daemon, &adapter, "a1").await;
            let ledger = Arc::new(TurnLedger::manual(daemon.clone()));
            Self {
                env,
                daemon,
                session,
                launch,
                adapter,
                ledger,
            }
        }

        fn hibernator(&self) -> Hibernator {
            self.env
                .hibernator(&self.daemon, self.adapter.clone())
                .with_ledger(self.ledger.clone())
        }

        /// Reopens the daemon (a crash) and boots with `adapter` and a fresh ledger standing in for the restarted runtime.
        async fn reboot(&mut self, adapter: Arc<FakeAdapter>) -> Vec<(SessionKey, Reconciled)> {
            self.reboot_as(adapter, None).await
        }

        /// [`Self::reboot`] into a daemon running as `process` (this test process when `None`).
        async fn reboot_as(
            &mut self,
            adapter: Arc<FakeAdapter>,
            process: Option<DaemonInstance>,
        ) -> Vec<(SessionKey, Reconciled)> {
            self.daemon.shutdown();
            self.daemon = match process {
                Some(process) => self.env.open_as(process),
                None => self.env.open(),
            };
            self.adapter = adapter;
            self.ledger = Arc::new(TurnLedger::manual(self.daemon.clone()));
            self.hibernator().reconcile_on_boot().await.expect("boot")
        }

        /// A rotation restart row for gen 1 → 2 recorded from the rig's own session, claimed at generation 1.
        async fn restart(&self, applied: bool) -> OutboxClaim {
            self.restart_from(applied, Some(self.session.clone())).await
        }

        /// A restart row enqueued at the agent's current fence and claimed at generation 1: a rotation whose seed record names `source` at gen 1, or an Owner restart for `None`.
        async fn restart_from(&self, applied: bool, source: Option<SessionKey>) -> OutboxClaim {
            let agent = self.session.agent_id.clone();
            bound::harness::write(&self.daemon, move |tx| {
                let origin = store::turn_fence(tx, &agent);
                let mut payload = serde_json::json!({
                    "kind": "restart_agent",
                    "origin": origin,
                });
                if let Some(source) = source {
                    let rotation = RestartRotation {
                        rotation_gen: 1,
                        target_session_gen: 2,
                        seed_ref: "rotation-seed:a1:1".into(),
                        retry: 0,
                    };
                    tx.put(v1::Artifact {
                        r#ref: Some(tx.make_ref("artifacts", &rotation.seed_ref, 1)),
                        source_revision: session_source_tag(&source, 1).unwrap(),
                        ..Default::default()
                    });
                    tx.internal().agents.get_mut(&agent).unwrap().rotation = Some(RotationIntent {
                        rotation_gen: 1,
                        target_session_gen: 2,
                        seed_ref: Some(rotation.seed_ref.clone()),
                        observed_tokens: 0,
                        turn_generation: origin.turn_gen,
                        pin_generation: origin.pin_gen,
                        state: match applied {
                            true => RotationState::Applied,
                            false => RotationState::Pending,
                        },
                    });
                    payload["rotation"] = serde_json::to_value(&rotation).unwrap();
                }
                tx.enqueue(
                    INTENT,
                    OUTBOX_KIND_RESTART_AGENT,
                    ("agents", &agent),
                    serde_json::to_vec(&payload).unwrap(),
                );
                Ok(())
            })
            .await
            .expect("enqueue restart");
            bound::harness::write(&self.daemon, |tx| {
                tx.sql.execute(
                    "UPDATE outbox SET state = 'claimed', claim_generation = 1 WHERE intent_key = ?1",
                    [INTENT],
                )?;
                Ok(())
            })
            .await
            .expect("claim restart");
            OutboxClaim {
                intent_key: INTENT.into(),
                claim_generation: 1,
            }
        }

        async fn plan(&self, claim: OutboxClaim) -> RetirePlan {
            let agent = self.session.agent_id.clone();
            let origin =
                bound::harness::write(&self.daemon, move |tx| Ok(store::turn_fence(tx, &agent)))
                    .await
                    .unwrap();
            RetirePlan {
                claim,
                origin,
                source: get(&self.daemon, &self.session).await.fence(),
            }
        }

        async fn phase(&self) -> RestartPhase {
            bound::harness::write(&self.daemon, |tx| {
                Ok(store::restart_row(tx, INTENT)?
                    .and_then(|row| row.envelopes.progress)
                    .unwrap_or_default()
                    .phase)
            })
            .await
            .unwrap()
        }

        async fn totals(&self) -> Vec<String> {
            self.daemon.read(|state| {
                state.internal.accounts["acct"]
                    .codex_thread_totals
                    .keys()
                    .cloned()
                    .collect()
            })
        }

        async fn set_attempt(&self, kind: AttemptKind, phase: AttemptPhase) -> ActiveAttempt {
            let attempt = ActiveAttempt {
                intent_key: "send:attempt".into(),
                turn_id: "t2".into(),
                turn_generation: 2,
                kind,
                key: AttemptKey {
                    harness_key: self.session.harness_key.clone(),
                    provider_key: self.session.provider_key.clone(),
                    account_key: self.session.account_key.clone(),
                },
                session_gen: 1,
                session_bind_token: self.launch.session_bind_token.clone(),
                pin_generation: 1,
                phase,
            };
            let (agent, recorded) = (self.session.agent_id.clone(), attempt.clone());
            bound::harness::write(&self.daemon, move |tx| {
                let meta = tx.internal().agents.get_mut(&agent).unwrap();
                meta.turn_id = recorded.turn_id.clone();
                meta.turn_generation = recorded.turn_generation;
                meta.turn_settled = false;
                meta.active_attempt = Some(recorded);
                let mut agent_row = tx.get::<v1::Agent>(&agent).cloned().unwrap();
                agent_row.state = Some(v1::AgentState::Running as i32);
                tx.put(agent_row);
                Ok(())
            })
            .await
            .unwrap();
            attempt
        }

        fn meta(&self) -> (Option<ActiveAttempt>, bool, Option<i32>) {
            self.daemon.read(|state| {
                let meta = &state.internal.agents["a1"];
                (
                    meta.active_attempt.clone(),
                    meta.turn_settled,
                    state.get::<v1::Agent>("a1").and_then(|agent| agent.state),
                )
            })
        }

        /// The Owner's ResumeAgent, then the cold recovery pass the outbox worker runs for it.
        async fn owner_recover(&self) -> akort_daemon_mission::mission::HeldRecovery {
            use akort_daemon_mission::mission::AgentRunner;
            let resumed = self
                .daemon
                .submit(
                    &common::owner(),
                    v1::ResumeAgentRequest {
                        meta: common::meta(
                            v1::Target {
                                environment_id: self.daemon.environment_id().to_owned(),
                                ..common::entity(&self.session.agent_id)
                            },
                            0,
                        ),
                        ..Default::default()
                    },
                )
                .await
                .expect("resume");
            common::assert_accepted(&resumed);
            let registry = akort_providers::registry::RuntimeTable::empty()
                .with(self.adapter.clone() as Arc<dyn RuntimeAdapter>);
            let runner = akort_daemon_harness::runner::PoolRunner::new(
                self.daemon.clone(),
                &registry,
                Arc::new(self.hibernator()),
                self.ledger.clone(),
            );
            runner.recover_held(&self.session.agent_id).await
        }

        /// Crashes right after `begin_retire` committed: the row is `hibernating` with its `retire:` marker.
        async fn crash_mid_retire(&self, claim: &OutboxClaim) {
            let plan = self.plan(claim.clone()).await;
            let (k, claim) = (self.session.clone(), claim.clone());
            bound::harness::write(&self.daemon, move |tx| {
                store::begin_retire(tx, &k, plan.source, plan.origin, &claim)
            })
            .await
            .expect("begin retire");
        }
    }

    fn calls_terminate(adapter: &FakeAdapter) -> bool {
        adapter
            .calls()
            .iter()
            .any(|call| matches!(call, FakeCall::Terminate(_)))
    }

    #[tokio::test]
    async fn warm_retire_commits_without_native_session_and_prunes_thread_totals() {
        let rig = Rig::warm("retire-warm", codex()).await;
        let claim = rig.restart(true).await;
        let outcome = rig
            .hibernator()
            .retire(&rig.session, rig.plan(claim).await)
            .await;
        let Ok(RetireOutcome::Retired(retired)) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(retired.state, HandleState::Hibernated);
        assert_eq!(
            (
                retired.external_session_id,
                retired.session_bind_token,
                retired.checkpoint_ref
            ),
            (None, None, None)
        );
        assert_eq!(rig.phase().await, RestartPhase::Retired);
        assert_eq!(rig.totals().await, vec!["other-thread".to_owned()]);
        assert!(calls_terminate(&rig.adapter));
    }

    #[tokio::test]
    async fn retire_cancels_the_provider_turn_before_terminate() {
        let rig = Rig::warm("retire-cancel", codex()).await;
        let claim = rig.restart(true).await;
        rig.set_attempt(
            AttemptKind::Send,
            AttemptPhase::Accepted {
                provider_turn_id: Some("pt-1".into()),
            },
        )
        .await;
        rig.adapter
            .script_cancel_provider_turn(CancelOutcome::Cancelled);
        let outcome = rig
            .hibernator()
            .retire(&rig.session, rig.plan(claim).await)
            .await;
        assert!(
            matches!(outcome, Ok(RetireOutcome::Retired(_))),
            "{outcome:?}"
        );
        let calls = rig.adapter.calls();
        let cancel = calls
            .iter()
            .position(|call| matches!(call, FakeCall::CancelProviderTurn { provider_turn_id, .. } if provider_turn_id == "pt-1"))
            .expect("cancelled by provider id");
        let terminate = calls
            .iter()
            .position(|call| matches!(call, FakeCall::Terminate(_)))
            .expect("terminated");
        assert!(cancel < terminate, "{calls:?}");
    }

    #[tokio::test]
    async fn retire_cancel_unknown_goes_recovery_hold_without_terminate() {
        let rig = Rig::warm("retire-cancel-unknown", codex()).await;
        let claim = rig.restart(true).await;
        rig.set_attempt(
            AttemptKind::Send,
            AttemptPhase::Accepted {
                provider_turn_id: Some("pt-1".into()),
            },
        )
        .await;
        let outcome = rig
            .hibernator()
            .retire(&rig.session, rig.plan(claim).await)
            .await;
        assert_eq!(outcome, Ok(RetireOutcome::RecoveryHold));
        assert!(
            !calls_terminate(&rig.adapter),
            "a running shared-host turn is never unbound"
        );
        let held = get(&rig.daemon, &rig.session).await;
        assert_eq!(held.state, HandleState::RecoveryHold);
        assert_eq!(held.checkpoint_ref.as_deref(), Some("retire:restart:test"));
        assert_eq!(rig.phase().await, RestartPhase::Retiring);
    }

    #[tokio::test]
    async fn unproven_exit_recovery_hold_no_spawn() {
        let rig = Rig::warm("retire-unproven", claude()).await;
        let claim = rig.restart(true).await;
        let hibernator = Hibernator::new(
            rig.daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            rig.env.clock.clone(),
            Arc::new(UnknownHost),
        )
        .with_launch_specs(test_specs())
        .with_adapter("claude", rig.adapter.clone());
        let outcome = hibernator.retire(&rig.session, rig.plan(claim).await).await;
        assert_eq!(outcome, Ok(RetireOutcome::RecoveryHold));
        let held = get(&rig.daemon, &rig.session).await;
        assert_eq!(held.state, HandleState::RecoveryHold);
        assert_eq!(
            held.external_session_id,
            Some(rig.launch.external_session_id.clone())
        );
        assert_eq!(rig.phase().await, RestartPhase::Retiring);
        assert_eq!(
            launches(&rig.adapter),
            1,
            "only the original launch; retire never spawns"
        );
    }

    #[tokio::test]
    async fn retire_with_a_moved_claim_or_turn_is_fenced_and_untouched() {
        let rig = Rig::warm("retire-fenced", codex()).await;
        let claim = rig.restart(true).await;
        let stale = OutboxClaim {
            claim_generation: 9,
            ..claim.clone()
        };
        let outcome = rig
            .hibernator()
            .retire(&rig.session, rig.plan(stale).await)
            .await;
        assert_eq!(
            outcome,
            Ok(RetireOutcome::Fenced(DispatchBlock::FenceMoved))
        );
        let moved = RetirePlan {
            origin: TurnFence {
                turn_gen: 7,
                pin_gen: 1,
            },
            ..rig.plan(claim).await
        };
        let outcome = rig.hibernator().retire(&rig.session, moved).await;
        assert_eq!(
            outcome,
            Ok(RetireOutcome::Fenced(DispatchBlock::FenceMoved))
        );
        assert_eq!(
            get(&rig.daemon, &rig.session).await.state,
            HandleState::Warm
        );
        assert_eq!(rig.phase().await, RestartPhase::Planned);
        assert!(!calls_terminate(&rig.adapter));
    }

    /// Hibernates the warm rig natively (no restart), leaving `hibernated` with its native id.
    async fn hibernate_natively(rig: &Rig) {
        rig.hibernator()
            .hibernate(&rig.session)
            .await
            .expect("hibernate");
        let cold = get(&rig.daemon, &rig.session).await;
        assert_eq!(cold.state, HandleState::Hibernated);
        assert!(cold.external_session_id.is_some());
    }

    #[tokio::test]
    async fn cold_retire_drops_native_session_in_one_tx() {
        let rig = Rig::warm("retire-cold", codex()).await;
        hibernate_natively(&rig).await;
        let claim = rig.restart(true).await;
        let before = rig.adapter.calls().len();
        let outcome = rig
            .hibernator()
            .retire(&rig.session, rig.plan(claim).await)
            .await;
        let Ok(RetireOutcome::Retired(retired)) = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(
            (retired.state, retired.external_session_id),
            (HandleState::Hibernated, None)
        );
        assert_eq!(rig.phase().await, RestartPhase::Retired);
        assert_eq!(rig.totals().await, vec!["other-thread".to_owned()]);
        assert_eq!(
            rig.adapter.calls().len(),
            before,
            "a cold source needs no runtime call"
        );
    }

    #[tokio::test]
    async fn cold_retire_with_a_moved_claim_is_fenced() {
        let rig = Rig::warm("retire-cold-fenced", codex()).await;
        hibernate_natively(&rig).await;
        let claim = OutboxClaim {
            claim_generation: 2,
            ..rig.restart(true).await
        };
        let outcome = rig
            .hibernator()
            .retire(&rig.session, rig.plan(claim).await)
            .await;
        assert_eq!(
            outcome,
            Ok(RetireOutcome::Fenced(DispatchBlock::FenceMoved))
        );
        let cold = get(&rig.daemon, &rig.session).await;
        assert_eq!(
            cold.external_session_id,
            Some(rig.launch.external_session_id.clone())
        );
        assert_eq!(rig.phase().await, RestartPhase::Planned);
        assert_eq!(rig.totals().await.len(), 2);
    }

    #[tokio::test]
    async fn crash_mid_retire_boot_finishes_and_resumes() {
        let mut rig = Rig::warm("retire-crash-mid", claude()).await;
        let claim = rig.restart(true).await;
        rig.crash_mid_retire(&claim).await;
        let outcomes = rig.reboot(claude()).await;
        assert_eq!(outcomes, vec![(rig.session.clone(), Reconciled::Retired)]);
        let retired = get(&rig.daemon, &rig.session).await;
        assert_eq!(
            (retired.state, retired.external_session_id),
            (HandleState::Hibernated, None)
        );
        assert_eq!(rig.phase().await, RestartPhase::Retired);
        let woke = rig.hibernator().wake(&rig.session).await.expect("relaunch");
        assert!(
            matches!(woke, WakeOutcome::Resumed { session_gen: 2, .. }),
            "{woke:?}"
        );
        assert!(
            rig.adapter
                .calls()
                .iter()
                .any(|call| matches!(call, FakeCall::Spawn(_)))
                && !rig
                    .adapter
                    .calls()
                    .iter()
                    .any(|call| matches!(call, FakeCall::Resume { .. })),
            "the target generation starts a fresh native session: {:?}",
            rig.adapter.calls()
        );
    }

    #[tokio::test]
    async fn relaunch_refuses_a_natively_hibernated_target_after_a_crash_before_seeding() {
        let mut rig = Rig::warm("relaunch-retired-fence", claude()).await;
        hibernate_natively(&rig).await;
        let claim = rig.restart(true).await;
        let plan = rig.plan(claim.clone()).await;
        let origin = plan.origin;
        let retired = rig.hibernator().retire(&rig.session, plan).await;
        assert!(
            matches!(retired, Ok(RetireOutcome::Retired(_))),
            "{retired:?}"
        );
        let woke = rig
            .hibernator()
            .relaunch_retired(&rig.session, &claim, origin)
            .await
            .expect("relaunch");
        assert!(
            matches!(woke, WakeOutcome::Resumed { session_gen: 2, .. }),
            "{woke:?}"
        );
        let outcomes = rig.reboot(claude()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::WarmReleased)]
        );
        let target = get(&rig.daemon, &rig.session).await;
        assert_eq!(target.state, HandleState::Hibernated);
        assert!(target.external_session_id.is_some());

        let again = rig
            .hibernator()
            .relaunch_retired(&rig.session, &claim, origin)
            .await
            .expect("relaunch");
        assert_eq!(again, WakeOutcome::Superseded(DispatchBlock::RecoveryHold));
        assert!(
            rig.adapter.calls().is_empty(),
            "nothing spawns or wakes natively: {:?}",
            rig.adapter.calls()
        );
        let held = get(&rig.daemon, &rig.session).await;
        assert_eq!(
            (held.state, held.session_gen, held.external_session_id),
            (HandleState::RecoveryHold, 2, target.external_session_id),
            "the refusal durably holds the unproven target"
        );
    }

    #[tokio::test]
    async fn stale_restart_at_boot_keeps_native_context() {
        let mut rig = Rig::warm("retire-stale", claude()).await;
        let claim = rig.restart(true).await;
        rig.crash_mid_retire(&claim).await;
        bound::harness::write(&rig.daemon, |tx| {
            tx.internal().agents.get_mut("a1").unwrap().turn_generation += 1;
            Ok(())
        })
        .await
        .unwrap();
        let outcomes = rig.reboot(claude()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RetireAbandoned)]
        );
        let kept = get(&rig.daemon, &rig.session).await;
        assert_eq!(kept.state, HandleState::Hibernated);
        assert_eq!(
            kept.external_session_id,
            Some(rig.launch.external_session_id.clone())
        );
        assert_eq!(kept.checkpoint_ref, None);
        assert_eq!(rig.phase().await, RestartPhase::Retiring);
    }

    #[tokio::test]
    async fn stopped_agent_at_boot_keeps_native_context() {
        let mut rig = Rig::warm("retire-stopped", claude()).await;
        let claim = rig.restart(true).await;
        rig.crash_mid_retire(&claim).await;
        bound::harness::write(&rig.daemon, |tx| {
            tx.internal().agents.get_mut("a1").unwrap().explicit_stop = true;
            Ok(())
        })
        .await
        .unwrap();
        let outcomes = rig.reboot(claude()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RetireAbandoned)]
        );
    }

    #[tokio::test]
    async fn superseded_rotation_at_boot_keeps_native_context() {
        let mut rig = Rig::warm("retire-superseded", claude()).await;
        let claim = rig.restart(false).await;
        rig.crash_mid_retire(&claim).await;
        let outcomes = rig.reboot(claude()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RetireAbandoned)]
        );
    }

    /// A shared-host source crashed mid-retire, then booted against the adapter `host` scripts from the rig's live launch.
    async fn shared_host_mid_retire(
        label: &str,
        adapter_key: &'static str,
        host: impl FnOnce(&Rig, &FakeAdapter),
    ) -> (Rig, Arc<FakeAdapter>, Vec<(SessionKey, Reconciled)>) {
        let mut rig = Rig::warm(
            label,
            Arc::new(FakeAdapter::new(adapter_key, RuntimeClass::Multiplexed)),
        )
        .await;
        let claim = rig.restart(true).await;
        rig.crash_mid_retire(&claim).await;
        let adapter = Arc::new(FakeAdapter::new(adapter_key, RuntimeClass::Multiplexed));
        host(&rig, &adapter);
        let outcomes = rig.reboot(adapter.clone()).await;
        (rig, adapter, outcomes)
    }

    fn reattaches(adapter: &FakeAdapter) -> usize {
        adapter
            .calls()
            .iter()
            .filter(|call| matches!(call, FakeCall::Reattach { .. }))
            .count()
    }

    #[tokio::test]
    async fn shared_host_crash_mid_retire_unbind_codex() {
        let (rig, host, outcomes) =
            shared_host_mid_retire("retire-sh-codex", "codex", |_, host| {
                host.script_reattach(Err(ReattachRefused::Absent));
            })
            .await;
        // Boot is read-only (owner decision): no provider call for a non-Warm shared-host row, so it is held.
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RecoveryHold)]
        );
        assert_eq!(
            reattaches(&host),
            0,
            "codex reattach may send thread/resume"
        );
        assert_eq!(
            rig.owner_recover().await,
            akort_daemon_mission::mission::HeldRecovery::Released
        );
        assert_eq!(rig.phase().await, RestartPhase::Retired);
    }

    #[tokio::test]
    async fn shared_host_crash_mid_retire_unbind_opencode() {
        let (rig, host, outcomes) =
            shared_host_mid_retire("retire-sh-opencode", "opencode", |rig, host| {
                host.script_reattach(Ok(Reattached {
                    launch: rig.launch.clone(),
                    session_gen: 1,
                }));
            })
            .await;
        // Boot is read-only (owner decision): it never reattaches or terminates; the Owner's pass does.
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RecoveryHold)]
        );
        assert!(!calls_terminate(&host), "boot never unbinds");
        assert_eq!(
            rig.owner_recover().await,
            akort_daemon_mission::mission::HeldRecovery::Released
        );
        assert!(
            calls_terminate(&host),
            "reattach then unbind proves NotRunning"
        );
        assert_eq!(rig.phase().await, RestartPhase::Retired);
    }

    #[tokio::test]
    async fn shared_host_transport_error_holds() {
        let (mut rig, _, outcomes) =
            shared_host_mid_retire("retire-sh-transport", "codex", |_, host| {
                host.script_reattach(Err(ReattachRefused::Mismatch));
            })
            .await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RecoveryHold)]
        );
        let held = get(&rig.daemon, &rig.session).await;
        assert_eq!(held.checkpoint_ref.as_deref(), Some("retire:restart:test"));
        assert_eq!(rig.phase().await, RestartPhase::Retiring);
        let recovered = Arc::new(FakeAdapter::new("codex", RuntimeClass::Multiplexed));
        recovered.script_reattach(Err(ReattachRefused::Absent));
        let outcomes = rig.reboot(recovered).await;
        // Boot is read-only (owner decision): the row stays held across reboots until the Owner's pass.
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RecoveryHold)]
        );
        assert_eq!(
            rig.owner_recover().await,
            akort_daemon_mission::mission::HeldRecovery::Released
        );
        assert_eq!(rig.phase().await, RestartPhase::Retired);
    }

    #[tokio::test]
    async fn dead_source_of_current_restart_released_as_retire() {
        let mut rig = Rig::warm("retire-dead-warm", claude()).await;
        rig.restart(true).await;
        let outcomes = rig.reboot(claude()).await;
        assert_eq!(outcomes, vec![(rig.session.clone(), Reconciled::Retired)]);
        let retired = get(&rig.daemon, &rig.session).await;
        assert_eq!(retired.external_session_id, None);
        assert_eq!(rig.phase().await, RestartPhase::Retired);
    }

    #[tokio::test]
    async fn dead_source_of_stale_restart_releases_natively() {
        let mut rig = Rig::warm("retire-dead-warm-stale", claude()).await;
        rig.restart(false).await;
        let outcomes = rig.reboot(claude()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::WarmReleased)]
        );
        assert!(
            get(&rig.daemon, &rig.session)
                .await
                .external_session_id
                .is_some()
        );
    }

    #[tokio::test]
    async fn open_attempt_without_settle_boot_holds() {
        let mut rig = Rig::warm("boot-open-attempt", claude()).await;
        rig.set_attempt(AttemptKind::Send, AttemptPhase::Reserved)
            .await;
        let outcomes = rig.reboot(claude()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RecoveryHold)]
        );
        let outcomes = rig.reboot(claude()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RecoveryHold)],
            "a proven exit never releases a session whose attempt is still open"
        );
        let (open, settled, _) = rig.meta();
        assert!(open.is_some() && !settled);
    }

    fn seed_ack() -> AttemptPhase {
        AttemptPhase::Accepted {
            provider_turn_id: Some("pt-seed".into()),
        }
    }

    #[tokio::test]
    async fn seed_ack_reattaches_tracking() {
        let mut rig = Rig::warm("seed-ack-track", codex()).await;
        let attempt = rig.set_attempt(AttemptKind::Seed, seed_ack()).await;
        let adapter = codex();
        adapter.script_reattach(Ok(Reattached {
            launch: rig.launch.clone(),
            session_gen: 1,
        }));
        adapter.script_resume_tracking(Ok(()));
        let outcomes = rig.reboot(adapter.clone()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::SeedTracked)]
        );
        let turn = TurnAttempt {
            intent_key: attempt.intent_key.clone(),
            turn_id: attempt.turn_id.clone(),
            turn_generation: attempt.turn_generation,
        };
        assert!(adapter.calls().contains(&FakeCall::ResumeTracking {
            attempt: turn.clone(),
            provider_turn_id: Some("pt-seed".into()),
        }));
        assert_eq!(
            get(&rig.daemon, &rig.session).await.state,
            HandleState::Warm
        );
        rig.ledger.settled("a1", &turn, TurnOutcome::Completed);
        rig.ledger.tick().await;
        let (open, settled, _) = rig.meta();
        assert_eq!(
            open, None,
            "the adopted seed's terminal callback settles through the fresh ledger"
        );
        assert!(settled);
    }

    #[tokio::test]
    async fn seed_exited_settles_interrupted() {
        let mut rig = Rig::warm("seed-ack-exited", claude()).await;
        rig.set_attempt(AttemptKind::Seed, seed_ack()).await;
        let outcomes = rig.reboot(claude()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::SeedSettledInterrupted)]
        );
        let (open, settled, state) = rig.meta();
        assert_eq!(open, None);
        assert!(settled);
        assert_eq!(state, Some(v1::AgentState::Waiting as i32));
        assert_eq!(
            get(&rig.daemon, &rig.session).await.state,
            HandleState::Hibernated
        );
    }

    #[tokio::test]
    async fn seed_unbound_shared_host_settles_interrupted() {
        let mut rig = Rig::warm("seed-ack-absent", codex()).await;
        rig.set_attempt(AttemptKind::Seed, seed_ack()).await;
        let adapter = codex();
        adapter.script_reattach(Err(ReattachRefused::Absent));
        let outcomes = rig.reboot(adapter).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::SeedSettledInterrupted)]
        );
        assert_eq!(rig.meta().0, None);
    }

    #[tokio::test]
    async fn seed_live_untrackable_goes_recovery_hold() {
        let mut rig = Rig::warm("seed-ack-untrackable", codex()).await;
        rig.set_attempt(AttemptKind::Seed, seed_ack()).await;
        let adapter = codex();
        adapter.script_reattach(Ok(Reattached {
            launch: rig.launch.clone(),
            session_gen: 1,
        }));
        let outcomes = rig.reboot(adapter.clone()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RecoveryHold)]
        );
        assert!(
            !calls_terminate(&adapter),
            "a live seed turn is never unbound"
        );
        let (open, settled, state) = rig.meta();
        assert!(open.is_some() && !settled);
        assert_eq!(state, Some(v1::AgentState::Running as i32));
    }

    async fn bump_turn(rig: &Rig) {
        bound::harness::write(&rig.daemon, |tx| {
            tx.internal().agents.get_mut("a1").unwrap().turn_generation += 1;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn cold_retire_against_a_newer_turn_is_fenced_and_keeps_native_session() {
        let rig = Rig::warm("retire-cold-newer-turn", codex()).await;
        hibernate_natively(&rig).await;
        let claim = rig.restart(true).await;
        let plan = rig.plan(claim).await;
        bump_turn(&rig).await;
        let outcome = rig.hibernator().retire(&rig.session, plan).await;
        assert_eq!(
            outcome,
            Ok(RetireOutcome::Fenced(DispatchBlock::FenceMoved))
        );
        let cold = get(&rig.daemon, &rig.session).await;
        assert_eq!(
            cold.external_session_id,
            Some(rig.launch.external_session_id.clone())
        );
        assert_eq!(rig.phase().await, RestartPhase::Planned);
    }

    #[tokio::test]
    async fn cold_retire_under_a_revoking_lease_or_stop_is_fenced() {
        let rig = Rig::warm("retire-cold-stopped", codex()).await;
        hibernate_natively(&rig).await;
        let claim = rig.restart(true).await;
        let plan = rig.plan(claim).await;
        bound::harness::write(&rig.daemon, |tx| {
            tx.internal().agents.get_mut("a1").unwrap().explicit_stop = true;
            Ok(())
        })
        .await
        .unwrap();
        let outcome = rig.hibernator().retire(&rig.session, plan).await;
        assert_eq!(outcome, Ok(RetireOutcome::Fenced(DispatchBlock::Stopped)));
        assert_eq!(rig.phase().await, RestartPhase::Planned);
    }

    #[tokio::test]
    async fn relaunch_retired_reserves_only_under_its_claim_and_origin() {
        let rig = Rig::warm("relaunch-retired", codex()).await;
        hibernate_natively(&rig).await;
        let claim = rig.restart(true).await;
        let plan = rig.plan(claim.clone()).await;
        let origin = plan.origin;
        assert!(matches!(
            rig.hibernator().retire(&rig.session, plan).await,
            Ok(RetireOutcome::Retired(_))
        ));
        let before = launches(&rig.adapter);
        let stale = OutboxClaim {
            claim_generation: 9,
            ..claim.clone()
        };
        let refused = rig
            .hibernator()
            .relaunch_retired(&rig.session, &stale, origin)
            .await;
        assert_eq!(
            refused,
            Ok(WakeOutcome::Superseded(DispatchBlock::FenceMoved))
        );
        let moved = TurnFence {
            turn_gen: origin.turn_gen + 1,
            ..origin
        };
        let refused = rig
            .hibernator()
            .relaunch_retired(&rig.session, &claim, moved)
            .await;
        assert_eq!(
            refused,
            Ok(WakeOutcome::Superseded(DispatchBlock::FenceMoved)),
            "an origin other than the restart's own never authorizes"
        );
        assert_eq!(launches(&rig.adapter), before);
        let woke = rig
            .hibernator()
            .relaunch_retired(&rig.session, &claim, origin)
            .await
            .expect("relaunch");
        assert!(
            matches!(woke, WakeOutcome::Resumed { session_gen: 2, .. }),
            "{woke:?}"
        );
    }

    #[tokio::test]
    async fn relaunch_retired_against_a_newer_turn_never_launches() {
        let rig = Rig::warm("relaunch-retired-newer", codex()).await;
        hibernate_natively(&rig).await;
        let claim = rig.restart(true).await;
        let plan = rig.plan(claim.clone()).await;
        let origin = plan.origin;
        assert!(matches!(
            rig.hibernator().retire(&rig.session, plan).await,
            Ok(RetireOutcome::Retired(_))
        ));
        bump_turn(&rig).await;
        let before = launches(&rig.adapter);
        let refused = rig
            .hibernator()
            .relaunch_retired(&rig.session, &claim, origin)
            .await;
        assert_eq!(
            refused,
            Ok(WakeOutcome::Superseded(DispatchBlock::FenceMoved))
        );
        assert_eq!(launches(&rig.adapter), before);
        assert_eq!(
            get(&rig.daemon, &rig.session).await.state,
            HandleState::Hibernated
        );
    }

    #[tokio::test]
    async fn old_account_handle_at_the_source_gen_never_consumes_the_retire() {
        let mut rig = Rig::warm("retire-old-account", claude()).await;
        let other_account = SessionKey {
            account_key: "acct-b".into(),
            ..rig.session.clone()
        };
        rig.restart_from(true, Some(other_account)).await;
        let outcomes = rig.reboot(claude()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::WarmReleased)]
        );
        assert!(
            get(&rig.daemon, &rig.session)
                .await
                .external_session_id
                .is_some()
        );
        assert_eq!(rig.phase().await, RestartPhase::Planned);
    }

    #[cfg(unix)]
    fn local_v1() -> Arc<FakeAdapter> {
        Arc::new(FakeAdapter::new("local-v1", RuntimeClass::InProcess))
    }

    /// An acked restart seed open on the rig's session, reserved by the daemon running as `process`.
    #[cfg(unix)]
    async fn in_process_seed(rig: &Rig, process: &DaemonInstance) -> ActiveAttempt {
        let attempt = rig.set_attempt(AttemptKind::Seed, seed_ack()).await;
        let (agent, stamped, instance) = (
            rig.session.agent_id.clone(),
            attempt.clone(),
            process.encode(),
        );
        bound::harness::write(&rig.daemon, move |tx| {
            tx.internal()
                .agents
                .get_mut(&agent)
                .expect("meta")
                .attempt_daemon = Some(akort_daemon_kernel::state::AttemptDaemon {
                intent_key: stamped.intent_key,
                turn_id: stamped.turn_id,
                turn_generation: stamped.turn_generation,
                instance,
                in_process: true,
            });
            Ok(())
        })
        .await
        .expect("stamp seed");
        attempt
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn same_process_reopen_never_releases_a_live_in_process_seed() {
        let mut rig = Rig::warm("inproc-same-process", local_v1()).await;
        let current = DaemonInstance::current().expect("procfs identity");
        let seed = in_process_seed(&rig, &current).await;
        let outcomes = rig.reboot(local_v1()).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RecoveryHold)]
        );
        assert_eq!(rig.meta().0, Some(seed));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_old_daemon_still_alive_after_releasing_the_lock_is_never_released() {
        let (mut old, old_process) = spawn_process();
        let mut rig = Rig::warm_as("inproc-old-alive", local_v1(), Some(old_process.clone())).await;
        let seed = in_process_seed(&rig, &old_process).await;
        let outcomes = rig.reboot_as(local_v1(), Some(exited_process())).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::RecoveryHold)]
        );
        assert_eq!(rig.meta().0, Some(seed));
        drop(old.stdin.take());
        old.wait().expect("old daemon exits");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_dead_old_daemon_releases_its_in_process_seed() {
        let old_process = exited_process();
        let mut rig = Rig::warm_as("inproc-old-dead", local_v1(), Some(old_process.clone())).await;
        in_process_seed(&rig, &old_process).await;
        let outcomes = rig.reboot_as(local_v1(), Some(exited_process())).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::SeedSettledInterrupted)]
        );
        assert_eq!(rig.meta().0, None);
    }

    /// Rewrites the rig's restart row payload as TEXT, which no reader can decode.
    async fn make_restart_unreadable(rig: &Rig) {
        bound::harness::write(&rig.daemon, |tx| {
            tx.sql.execute(
                "UPDATE outbox SET payload = CAST(payload AS TEXT) WHERE intent_key = ?1",
                [INTENT],
            )?;
            Ok(())
        })
        .await
        .expect("rewrite restart as TEXT");
    }

    async fn outbox_state(daemon: &AkortDaemon, intent_key: &str) -> String {
        let key = intent_key.to_owned();
        bound::harness::write(daemon, move |tx| {
            Ok(tx.sql.query_row(
                "SELECT state FROM outbox WHERE intent_key = ?1",
                [&key],
                |row| row.get::<_, String>(0),
            )?)
        })
        .await
        .expect("outbox state")
    }

    /// Review r1 #3: one unreadable restart row holds only its own handle, with a diagnostic, and boot reconciles the rest.
    #[tokio::test]
    async fn an_unreadable_restart_row_holds_only_its_handle_at_boot() {
        let mut rig = Rig::warm("restart-unreadable-boot", claude()).await;
        let (other, _) = seed_warm(&rig.daemon, &rig.adapter, "a2").await;
        rig.restart(true).await;
        make_restart_unreadable(&rig).await;
        let mut outcomes = rig.reboot(claude()).await;
        outcomes.sort_by(|left, right| left.0.agent_id.cmp(&right.0.agent_id));
        assert_eq!(
            outcomes,
            vec![
                (rig.session.clone(), Reconciled::RecoveryHold),
                (other.clone(), Reconciled::WarmReleased),
            ]
        );
        assert!(rig.daemon.uncertain_outbox_intents().contains_key(INTENT));
        assert_eq!(
            get(&rig.daemon, &other).await.state,
            HandleState::Hibernated
        );
    }

    #[tokio::test]
    async fn owner_recovery_after_proven_exit_closes_an_unreadable_restart_row() {
        let mut rig = Rig::warm("restart-unreadable-owner", claude()).await;
        rig.restart(true).await;
        make_restart_unreadable(&rig).await;
        rig.reboot(claude()).await;
        assert_eq!(
            rig.owner_recover().await,
            akort_daemon_mission::mission::HeldRecovery::Released
        );
        assert_eq!(outbox_state(&rig.daemon, INTENT).await, "done");
        assert!(rig.daemon.uncertain_outbox_intents().is_empty());
        assert_eq!(
            get(&rig.daemon, &rig.session).await.state,
            HandleState::Hibernated
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn owner_restart_retires_a_source_boot_already_released() {
        let mut rig =
            Rig::warm_as("retire-owner-released", local_v1(), Some(exited_process())).await;
        let outcomes = rig.reboot_as(local_v1(), Some(exited_process())).await;
        assert_eq!(
            outcomes,
            vec![(rig.session.clone(), Reconciled::WarmReleasedViaHandoff)]
        );
        assert_eq!(
            get(&rig.daemon, &rig.session).await.external_session_id,
            None
        );
        let claim = rig.restart_from(true, None).await;
        let outcome = rig
            .hibernator()
            .retire(&rig.session, rig.plan(claim).await)
            .await;
        assert!(
            matches!(outcome, Ok(RetireOutcome::Retired(_))),
            "an already-released Owner source never stalls: {outcome:?}"
        );
        assert_eq!(rig.phase().await, RestartPhase::Retired);
    }

    /// A shared-host adapter whose terminate signals a process without confirming exit.
    struct SignalsOnly(Arc<FakeAdapter>);

    impl RuntimeAdapter for SignalsOnly {
        fn adapter_key(&self) -> &'static str {
            self.0.adapter_key()
        }

        fn runtime_class(&self) -> RuntimeClass {
            self.0.runtime_class()
        }

        fn prepare<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
        ) -> Io<'a, Result<Prepared, PoolError>> {
            self.0.prepare(key, spec)
        }

        fn spawn<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            self.0.spawn(key, spec, binding)
        }

        fn resume<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            external_session_id: &'a str,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            self.0.resume(key, spec, external_session_id, binding)
        }

        fn reattach<'a>(
            &'a self,
            key: &'a SessionKey,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<Reattached, ReattachRefused>> {
            self.0.reattach(key, binding)
        }

        fn terminate<'a>(
            &'a self,
            _launch: &'a SessionLaunch,
        ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
            Box::pin(async { Ok(TerminateOutcome::Signaled) })
        }
    }

    #[tokio::test]
    async fn retire_never_trusts_a_bare_signal_from_a_shared_host() {
        let rig = Rig::warm("retire-bare-signal", codex()).await;
        let claim = rig.restart(true).await;
        let hibernator = rig
            .env
            .hibernator(&rig.daemon, Arc::new(SignalsOnly(rig.adapter.clone())));
        let outcome = hibernator.retire(&rig.session, rig.plan(claim).await).await;
        assert_eq!(outcome, Ok(RetireOutcome::RecoveryHold));
        let held = get(&rig.daemon, &rig.session).await;
        assert_eq!(held.state, HandleState::RecoveryHold);
        assert_eq!(rig.phase().await, RestartPhase::Retiring);
    }
}

/// H6: a launch that outran a ForceRelease must not publish warm (or register its process) while the agent is fenced.
#[tokio::test]
async fn commit_resumed_respects_admission_fence() {
    let env = Env::new("resume-admission-fence");
    let daemon = env.open();
    let session = key("a1", "claude");
    let binding = SessionBinding {
        session_gen: 2,
        resume_attempt_id: "attempt-fenced".into(),
        control_channel_uri: None,
        session_bind_token: "bind-fenced".into(),
    };
    let row = resuming_row(&session, LaunchMarker::Spawning, &binding, "ext-fenced");
    let fence = row.fence();
    bound::harness::write(&daemon, move |tx| {
        store::put_handle(tx, &row)?;
        let lease = v1::Lease {
            r#ref: Some(tx.make_ref("leases", "lease-fenced", 1)),
            holder_id: "a1".into(),
            state: Some(v1::LeaseState::Revoking as i32),
            ..Default::default()
        };
        tx.put(lease);
        Ok(())
    })
    .await
    .expect("seed a revoking lease over a spawning launch");
    let launch = SessionLaunch {
        pid: Some(std::process::id()),
        start_identity: ProcfsHost::start_identity(std::process::id()),
        external_session_id: "ext-fenced".into(),
        control_channel_uri: None,
        session_bind_token: "bind-fenced".into(),
        process_group_token: None,
    };
    let commit = |launch: SessionLaunch| {
        let target = session.clone();
        bound::harness::write(&daemon, move |tx| {
            store::commit_resumed(tx, &target, fence, &launch, 0)
        })
    };

    let refused = commit(launch.clone()).await;
    assert!(
        matches!(
            refused,
            Err(store::StoreError::Blocked(
                store::DispatchBlock::AdmissionFenced
            ))
        ),
        "{refused:?}"
    );
    let held = get(&daemon, &session).await;
    assert_eq!((held.state, held.fence()), (HandleState::Resuming, fence));
    let target = session.clone();
    let process = bound::harness::write(&daemon, move |tx| Ok(store::session_process(tx, &target)))
        .await
        .expect("read");
    assert!(process.is_none(), "no process registered past the fence");

    bound::harness::write(&daemon, |tx| {
        tx.remove::<v1::Lease>("lease-fenced");
        Ok(())
    })
    .await
    .expect("release");
    let warm = commit(launch).await.expect("unfenced commit");
    assert_eq!(warm.state, HandleState::Warm);
    common::shutdown(daemon);
}

/// W7a #5: a verified shared-host reattach under a REVOKING lease holds that one session (binding kept); boot goes on.
#[tokio::test]
async fn a_fenced_reattach_at_boot_holds_the_session_and_boot_continues() {
    let env = Env::new("resume-reattach-fenced");
    let session = key("a1", "codex");
    let daemon = env
        .crash_at(&session, codex(), Boundary::Launched, None)
        .await;
    let persisted = get(&daemon, &session).await;
    let binding = persisted.binding().expect("binding persisted");
    bound::harness::write(&daemon, |tx| {
        let lease = v1::Lease {
            r#ref: Some(tx.make_ref("leases", "lease-boot-fenced", 1)),
            holder_id: "a1".into(),
            state: Some(v1::LeaseState::Revoking as i32),
            ..Default::default()
        };
        tx.put(lease);
        Ok(())
    })
    .await
    .expect("revoking lease");
    let launch = store::launch_of(&persisted, None);
    let adapter = codex();
    adapter.script_reattach(Ok(Reattached {
        launch: launch.clone(),
        session_gen: persisted.session_gen,
    }));

    let outcomes = env
        .hibernator(&daemon, adapter)
        .reconcile_on_boot()
        .await
        .expect("boot never aborts on a fenced session");
    assert_eq!(outcomes, vec![(session.clone(), Reconciled::RecoveryHold)]);
    let held = get(&daemon, &session).await;
    assert_eq!(held.state, HandleState::RecoveryHold);
    assert_eq!(
        held.binding(),
        Some(binding),
        "the verified binding is kept"
    );
    assert_eq!(held.external_session_id, Some(launch.external_session_id));
    common::shutdown(daemon);
}
