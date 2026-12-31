use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("akort-activate-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const ACTIVE_STATE: &str = r#"{"revision":4,"cancel_epoch":0,"policy":{"auto_check":true,"auto_stage":true,"channel":0,"drain_grace_secs":60,"manifest_url":null},"phase":5,"available":null,"staged":null,"progress":null,"last_error":null,"last_checked_at_ms":null,"active_update_id":"upd-1","pending_target":1,"pending_desktop_handoff":null,"pending_daemon_activation":null,"pending_desktop_receipt":null}"#;
const ENV: &str = "env-activate";
const OLD_BINARY: &[u8] = b"#!/bin/sh\necho old\n";
const NEW_BINARY: &[u8] = b"#!/bin/sh\necho new\n";

struct Fixture {
    _root: TempDir,
    state_dir: PathBuf,
    binary: PathBuf,
    plan: ActivationPlan,
}

fn fixture_with_artifact(label: &str, artifact_bytes: &[u8]) -> Fixture {
    let root = TempDir::new(label);
    let state_dir = root.0.join("state");
    crate::ipc::ensure_private_dir(&state_dir).expect("state dir");
    let bin_dir = root.0.join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    let binary = bin_dir.join(DAEMON_BINARY_NAME);
    std::fs::write(&binary, OLD_BINARY).expect("old binary");
    let artifact = root.0.join("artifact.bin");
    std::fs::write(&artifact, artifact_bytes).expect("artifact");
    let mut conn = Connection::open(state_dir.join(DATABASE_FILE)).expect("db");
    conn.pragma_update(None, "journal_mode", "WAL")
        .expect("wal");
    storage::migrate_schema(&mut conn).expect("migrate");
    conn.execute(
        "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, 'epoch', '2026-01-01T00:00:00Z')",
        [ENV],
    )
    .expect("environment");
    storage::set_meta(&conn, "updater.state.v1", ACTIVE_STATE).expect("seed state");
    let plan = ActivationPlan {
        update_id: "upd-1".into(),
        version: "2.0.0".into(),
        from_version: "1.0.0".into(),
        drain_mode: v1::UpdateDrainMode::HibernateNow,
        drain_grace_secs: 1,
        staged_sha256: storage::sha256_file_hex(&artifact).expect("sha"),
        artifact_path: artifact,
        state_dir: state_dir.clone(),
    };
    Fixture {
        _root: root,
        state_dir,
        binary,
        plan,
    }
}

fn fixture(label: &str) -> Fixture {
    fixture_with_artifact(label, NEW_BINARY)
}

fn entries() -> Vec<ResumeHandoffEntry> {
    vec![
        ResumeHandoffEntry {
            hibernated: true,
            ..ResumeHandoffEntry::for_agent("agent-1")
        },
        ResumeHandoffEntry {
            control_channel_uri: Some("unix:///run/akort/host.sock".into()),
            session_bind_token: Some("bind-2".into()),
            ..ResumeHandoffEntry::for_agent("agent-2")
        },
        ResumeHandoffEntry::for_agent("agent-1"),
    ]
}

struct FakeRuntime {
    binary: PathBuf,
    preflight_fails: bool,
    faults: HashMap<ActivationFaultPoint, FaultAction>,
    calls: Mutex<Vec<String>>,
}

impl FakeRuntime {
    fn new(binary: &Path) -> Self {
        Self {
            binary: binary.to_path_buf(),
            preflight_fails: false,
            faults: HashMap::new(),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn call(&self, name: impl Into<String>) {
        self.calls.lock().push(name.into());
    }
}

impl ActivationRuntimeHooks for FakeRuntime {
    fn close_admission(&self) -> HookFuture<'_, ()> {
        self.call("close_admission");
        Box::pin(async { Ok(()) })
    }

    fn drain(
        &self,
        mode: v1::UpdateDrainMode,
        _grace: Duration,
    ) -> HookFuture<'_, Vec<ResumeHandoffEntry>> {
        self.call(format!("drain:{mode:?}"));
        Box::pin(async { Ok(entries()) })
    }

    fn record_resume_list<'a>(
        &'a self,
        update_id: &'a str,
        entries: &'a [ResumeHandoffEntry],
    ) -> HookFuture<'a, ()> {
        self.call(format!("record:{update_id}:{}", entries.len()));
        Box::pin(async { Ok(()) })
    }

    fn release_runtime(&self) -> HookFuture<'_, ()> {
        self.call("release");
        Box::pin(async { Ok(()) })
    }

    fn launch_committed_candidate<'a>(
        &'a self,
        _binary: &'a Path,
        _state_dir: &'a Path,
    ) -> HookFuture<'a, ()> {
        self.call("launch");
        Box::pin(async { Ok(()) })
    }

    fn resume_after_rollback(&self, runtime_released: bool) -> HookFuture<'_, ()> {
        self.call(format!("resume_after_rollback:{runtime_released}"));
        Box::pin(async { Ok(()) })
    }

    fn current_binary_path(&self) -> Result<PathBuf, DaemonError> {
        Ok(self.binary.clone())
    }

    fn run_candidate_preflight<'a>(
        &'a self,
        candidate: &'a Path,
        state_dir: &'a Path,
        update_id: &'a str,
    ) -> HookFuture<'a, ()> {
        Box::pin(async move {
            assert_eq!(std::fs::read(candidate)?, NEW_BINARY);
            verify_preflight_fence(state_dir, update_id)?;
            let conn = open_raw(&state_dir.join(DATABASE_FILE))?;
            storage::set_meta(&conn, "candidate.ran", "1")?;
            if self.preflight_fails {
                return Err(DaemonError::Invalid("candidate preflight failed".into()));
            }
            Ok(())
        })
    }

    fn fault(&self, point: ActivationFaultPoint) -> FaultAction {
        self.faults
            .get(&point)
            .cloned()
            .unwrap_or(FaultAction::Continue)
    }
}

fn candidate_ran(state_dir: &Path) -> bool {
    let conn = Connection::open(state_dir.join(DATABASE_FILE)).expect("open db");
    storage::read_meta(&conn, "candidate.ran")
        .expect("meta")
        .is_some()
}

fn updater_state(state_dir: &Path) -> serde_json::Value {
    let conn = Connection::open(state_dir.join(DATABASE_FILE)).expect("open db");
    let raw = storage::read_meta(&conn, "updater.state.v1")
        .expect("meta")
        .expect("state");
    serde_json::from_str(&raw).expect("json")
}

fn assert_rolled_back(fx: &Fixture) {
    assert_eq!(std::fs::read(&fx.binary).expect("binary"), OLD_BINARY);
    assert!(!prev_binary_path(&fx.binary).expect("prev").exists());
    assert!(
        !candidate_ran(&fx.state_dir),
        "the candidate's writes are gone"
    );
    assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
    assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    let state = updater_state(&fx.state_dir);
    assert_eq!(state["phase"], v1::UpdatePhase::RolledBack as i32);
    assert!(state["active_update_id"].is_null());
    assert!(state["pending_daemon_activation"].is_null());
    let handoff = read_resume_handoff(&fx.state_dir)
        .expect("handoff")
        .expect("the handoff survives a rollback");
    assert_eq!(handoff.update_id, "upd-1");
    assert_eq!(handoff.environment_id, ENV);
    assert_eq!(handoff.entries.len(), 2, "duplicate agents collapse");
    assert!(handoff.pre_update_db_sha256.is_some());
}

async fn crash_at(fx: &Fixture, point: ActivationFaultPoint) {
    let mut runtime = FakeRuntime::new(&fx.binary);
    runtime.faults.insert(point, FaultAction::Crash);
    run_activation(&fx.plan, &runtime)
        .await
        .expect_err("crashed");
}

#[tokio::test]
async fn a_precommit_failure_restores_database_and_binary_and_keeps_the_handoff() {
    let fx = fixture("precommit-fail");
    let mut runtime = FakeRuntime::new(&fx.binary);
    runtime.preflight_fails = true;
    let error = run_activation(&fx.plan, &runtime)
        .await
        .expect_err("preflight fails");
    assert!(
        error.to_string().contains("candidate preflight failed"),
        "{error}"
    );
    assert_rolled_back(&fx);
    let calls = runtime.calls.lock().clone();
    assert_eq!(
        calls,
        [
            "close_admission",
            "drain:HibernateNow",
            "record:upd-1:2",
            "release",
            "resume_after_rollback:true",
        ]
    );
    assert_eq!(
        check_update_lock_for_launch(&fx.state_dir).expect("launch"),
        UpdateLaunchAction::NormalBoot
    );
}

#[tokio::test]
async fn a_crash_before_commit_rolls_back_on_the_next_boot() {
    let fx = fixture("crash-precommit");
    crash_at(&fx, ActivationFaultPoint::AfterPreflight).await;
    assert!(candidate_ran(&fx.state_dir));
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("state");
    assert!(!lock.activation_committed);
    assert_eq!(
        lock.prev_binary_sha256.as_deref(),
        Some(
            storage::sha256_file_hex(&prev_binary_path(&fx.binary).expect("prev"))
                .expect("sha")
                .as_str()
        )
    );
    match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("recover") {
        BootRecovery::RolledBack {
            relaunch_required,
            state,
        } => {
            assert!(
                relaunch_required,
                "the candidate image must relaunch the predecessor"
            );
            assert_eq!(state.current_binary_path, fx.binary);
        }
        other => panic!("expected a rollback, got {other:?}"),
    }
    assert_rolled_back(&fx);
}

#[tokio::test]
async fn a_second_crash_mid_rollback_finishes_on_the_next_boot() {
    let fx = fixture("crash-in-rollback");
    crash_at(&fx, ActivationFaultPoint::AfterPreflight).await;
    {
        let mut guard = reclaim_update_lock(&fx.state_dir)
            .expect("reclaim")
            .expect("lock");
        restore_pre_update_files(&mut guard).expect("restore");
        record_rolled_back(&fx.state_dir, "upd-1", "first attempt", true).expect("record");
        assert!(guard.state.db_restored && guard.state.binary_restored);
    }
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_some()
    );
    assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
    assert!(matches!(
        recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("second boot"),
        BootRecovery::RolledBack {
            relaunch_required: false,
            ..
        }
    ));
    assert_rolled_back(&fx);
}

#[tokio::test]
async fn rollback_refuses_a_predecessor_binary_that_is_not_the_recorded_one() {
    let fx = fixture("prev-tamper");
    crash_at(&fx, ActivationFaultPoint::AfterSwap).await;
    let prev = prev_binary_path(&fx.binary).expect("prev");
    std::fs::write(&prev, b"#!/bin/sh\necho older\n").expect("stale prev");
    assert!(matches!(
        recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0"),
        Err(DaemonError::QuarantineRejected(_))
    ));
    assert_eq!(std::fs::read(&fx.binary).expect("binary"), NEW_BINARY);
    let lock = read_update_lock_state(&fx.state_dir)
        .expect("lock")
        .expect("kept for the next attempt");
    assert!(lock.db_restored && !lock.binary_restored);
}

#[tokio::test]
async fn a_crash_before_the_swap_never_touches_an_older_prev() {
    let fx = fixture("no-swap");
    let prev = prev_binary_path(&fx.binary).expect("prev");
    std::fs::write(&prev, b"#!/bin/sh\necho ancient\n").expect("older prev");
    crash_at(&fx, ActivationFaultPoint::AfterSnapshot).await;
    recover_interrupted_update_on_boot(&fx.state_dir, "1.0.0").expect("recover");
    assert_eq!(std::fs::read(&fx.binary).expect("binary"), OLD_BINARY);
    assert_eq!(
        std::fs::read(&prev).expect("prev"),
        b"#!/bin/sh\necho ancient\n"
    );
}

#[tokio::test]
async fn an_injected_failure_before_release_rolls_back_without_a_snapshot() {
    let fx = fixture("fail-after-drain");
    let mut runtime = FakeRuntime::new(&fx.binary);
    runtime.faults.insert(
        ActivationFaultPoint::AfterDrain,
        FaultAction::Fail("drain check".into()),
    );
    run_activation(&fx.plan, &runtime)
        .await
        .expect_err("failed");
    assert_eq!(std::fs::read(&fx.binary).expect("binary"), OLD_BINARY);
    assert!(!fx.state_dir.join(UPDATE_LOCK_FILE).exists());
    assert!(read_resume_handoff(&fx.state_dir).expect("read").is_some());
    assert_eq!(
        runtime.calls.lock().last().map(String::as_str),
        Some("resume_after_rollback:false")
    );
}

#[test]
fn the_preflight_fence_admits_only_the_live_supervisors_current_preflight() {
    let fx = fixture("fence");
    let mut guard = acquire_update_lock(&fx.state_dir, lock_state(&fx)).expect("lock");
    assert!(
        verify_preflight_fence(&fx.state_dir, "upd-0").is_err(),
        "not in preflight yet"
    );
    guard
        .update(|state| state.phase = UpdateLockPhase::Preflight)
        .expect("preflight");
    verify_preflight_fence(&fx.state_dir, "upd-0").expect("live preflight");
    assert!(verify_preflight_fence(&fx.state_dir, "upd-other").is_err());
    guard
        .update(|state| state.phase = UpdateLockPhase::RecoveringRollback)
        .expect("recovering");
    assert!(verify_preflight_fence(&fx.state_dir, "upd-0").is_err());
    guard
        .update(|state| state.phase = UpdateLockPhase::Preflight)
        .expect("preflight again");
    drop(guard);
    assert!(
        verify_preflight_fence(&fx.state_dir, "upd-0").is_err(),
        "a dead supervisor fails the fence closed"
    );
}

#[derive(Default)]
struct FakeBoot {
    resumed: Mutex<Vec<String>>,
    outcomes: Mutex<Vec<DaemonActivationOutcome>>,
    store_pending: Mutex<Option<Vec<ResumeHandoffEntry>>>,
    imported: Mutex<usize>,
}

impl BootRecoveryHooks for FakeBoot {
    fn import_handoff<'a>(
        &'a self,
        handoff: &'a UpdateResumeHandoff,
        _activation_committed_at_ms: i64,
    ) -> HookFuture<'a, usize> {
        *self.imported.lock() += 1;
        let mut store = self.store_pending.lock();
        if store.is_none() {
            *store = Some(handoff.pending().cloned().collect());
        }
        Box::pin(async move { Ok(handoff.pending().count()) })
    }

    fn pending_resumes<'a>(
        &'a self,
        _update_id: &'a str,
    ) -> HookFuture<'a, Vec<ResumeHandoffEntry>> {
        let pending = self.store_pending.lock().clone().unwrap_or_default();
        Box::pin(async move { Ok(pending) })
    }

    fn resume_agent<'a>(&'a self, entry: &'a ResumeHandoffEntry) -> HookFuture<'a, ()> {
        self.resumed.lock().push(entry.agent_id.clone());
        Box::pin(async { Ok(()) })
    }

    fn mark_resumed_in_store<'a>(
        &'a self,
        _update_id: &'a str,
        agent_id: &'a str,
    ) -> HookFuture<'a, ()> {
        if let Some(store) = self.store_pending.lock().as_mut() {
            store.retain(|entry| entry.agent_id != agent_id);
        }
        Box::pin(async { Ok(()) })
    }

    fn record_outcome<'a>(
        &'a self,
        _update_id: &'a str,
        outcome: DaemonActivationOutcome,
        _error: Option<&'a str>,
    ) -> HookFuture<'a, ()> {
        self.outcomes.lock().push(outcome);
        Box::pin(async { Ok(()) })
    }
}

async fn committed_crash(fx: &Fixture) -> UpdateLockState {
    crash_at(fx, ActivationFaultPoint::AfterCommit).await;
    match recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("recover") {
        BootRecovery::ForwardPending(state) => state,
        other => panic!("expected forward recovery, got {other:?}"),
    }
}

#[tokio::test]
async fn a_crash_after_commit_recovers_forward_and_resumes_each_agent_once() {
    let fx = fixture("crash-postcommit");
    let state = committed_crash(&fx).await;
    assert!(state.activation_committed);
    assert_eq!(state.phase, UpdateLockPhase::Committed);
    assert!(
        candidate_ran(&fx.state_dir),
        "the migrated candidate database is kept"
    );
    assert_eq!(std::fs::read(&fx.binary).expect("binary"), NEW_BINARY);
    assert!(!fx.state_dir.join(PRE_UPDATE_DB_FILE).exists());
    let conn = Connection::open(fx.state_dir.join(DATABASE_FILE)).expect("db");
    assert!(
        storage::get_update_activation(&conn, "upd-1")
            .expect("activation")
            .is_some_and(|activation| activation.activation_committed_at_ms.is_some()),
        "the database recorded the commit"
    );
    drop(conn);

    mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-1", 7).expect("one resumed");
    let boot = FakeBoot::default();
    let resumed = recover_forward_after_commit(&fx.state_dir, &state, &boot)
        .await
        .expect("forward");
    assert_eq!(resumed, 1);
    assert_eq!(boot.resumed.lock().as_slice(), ["agent-2"]);
    assert_eq!(
        boot.outcomes.lock().as_slice(),
        [DaemonActivationOutcome::Completed]
    );
    assert!(read_resume_handoff(&fx.state_dir).expect("read").is_none());
    assert_eq!(
        check_update_lock_for_launch(&fx.state_dir).expect("launch"),
        UpdateLaunchAction::NormalBoot
    );
    assert!(!is_activation_locked(&fx.state_dir));
}

#[tokio::test]
async fn forward_recovery_heals_a_crash_between_the_store_mark_and_the_handoff_mark() {
    let fx = fixture("forward-heal");
    let state = committed_crash(&fx).await;
    let boot = FakeBoot::default();
    *boot.store_pending.lock() = Some(Vec::new());
    let resumed = recover_forward_after_commit(&fx.state_dir, &state, &boot)
        .await
        .expect("forward");
    assert_eq!(resumed, 0, "the store already resumed both agents");
    assert!(boot.resumed.lock().is_empty());
    assert!(read_resume_handoff(&fx.state_dir).expect("read").is_none());
    assert!(
        read_update_lock_state(&fx.state_dir)
            .expect("lock")
            .is_none()
    );
}

fn lock_state(fx: &Fixture) -> UpdateLockState {
    let plan = ActivationPlan {
        update_id: "upd-0".into(),
        ..fx.plan.clone()
    };
    UpdateLockState::draining(&plan, fx.binary.clone(), 1).expect("lock state")
}

#[test]
fn a_draining_state_carries_the_plan_and_nothing_done_yet() {
    let fx = fixture("draining");
    let state = UpdateLockState::draining(&fx.plan, fx.binary.clone(), 42).expect("state");
    assert_eq!(state.schema_version, UPDATE_LOCK_SCHEMA_VERSION);
    assert_eq!(state.update_id, "upd-1");
    assert_eq!(state.from_version, "1.0.0");
    assert_eq!(state.to_version, "2.0.0");
    assert_eq!((state.pid, state.started_at_ms), (std::process::id(), 42));
    assert_eq!(state.phase, UpdateLockPhase::Draining);
    assert!(!state.activation_committed);
    assert!(!state.binary_swapped && !state.db_restored && !state.binary_restored);
    assert_eq!(
        state.pre_update_db_path,
        fx.state_dir.join(PRE_UPDATE_DB_FILE)
    );
    assert_eq!(
        state.handoff_path,
        fx.state_dir.join(UPDATE_RESUME_HANDOFF_FILE)
    );
    assert_eq!(state.current_binary_path, fx.binary);
    assert_eq!(
        state.prev_binary_path,
        fx.binary
            .with_file_name(format!("{DAEMON_BINARY_NAME}.prev"))
    );
    assert_eq!(state.candidate_binary_path, fx.plan.artifact_path);
    assert!(matches!(
        UpdateLockState::draining(&fx.plan, PathBuf::from("/"), 42),
        Err(DaemonError::Invalid(_))
    ));
}

#[test]
fn a_lock_state_missing_any_field_is_refused() {
    let fx = fixture("lock-fields");
    write_update_lock_state(&fx.state_dir, &lock_state(&fx)).expect("write");
    assert_eq!(
        read_update_lock_state(&fx.state_dir).expect("read"),
        Some(lock_state(&fx))
    );
    let written = serde_json::to_value(lock_state(&fx)).expect("json");
    for key in written.as_object().expect("object").keys() {
        let mut body = written.clone();
        body.as_object_mut().expect("object").remove(key);
        std::fs::write(fx.state_dir.join(UPDATE_LOCK_FILE), body.to_string()).expect("write");
        assert!(
            matches!(
                check_update_lock_for_launch(&fx.state_dir),
                Err(DaemonError::QuarantineRejected(_))
            ),
            "without {key}"
        );
        assert!(is_activation_locked(&fx.state_dir), "without {key}");
    }
}

#[tokio::test]
async fn a_live_update_lock_excludes_launches_and_new_activations() {
    let fx = fixture("live-lock");
    let runtime = FakeRuntime::new(&fx.binary);
    let guard = acquire_update_lock(&fx.state_dir, lock_state(&fx)).expect("lock");
    assert!(check_update_lock_for_launch(&fx.state_dir).is_err());
    assert!(is_activation_locked(&fx.state_dir));
    assert!(run_activation(&fx.plan, &runtime).await.is_err());
    assert!(
        runtime.calls.lock().is_empty(),
        "nothing ran under a held lock"
    );
    guard.clear().expect("clear");
    assert!(!is_activation_locked(&fx.state_dir));
    assert_eq!(
        check_update_lock_for_launch(&fx.state_dir).expect("launch"),
        UpdateLaunchAction::NormalBoot
    );
}

#[tokio::test]
async fn the_handoff_detects_tampering_and_resumes_after_rollback_once() {
    let fx = fixture("handoff");
    let handoff = UpdateResumeHandoff::new("upd-1", ENV, entries(), 3).expect("handoff");
    write_resume_handoff(&fx.state_dir, &handoff).expect("write");
    assert!(mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-2", 9).expect("mark"));
    assert!(!mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-2", 10).expect("again"));
    assert!(mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-9", 9).is_err());

    let boot = FakeBoot::default();
    assert_eq!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &boot)
            .await
            .expect("resume"),
        1
    );
    assert_eq!(*boot.imported.lock(), 1, "the store imports first");
    assert_eq!(boot.resumed.lock().as_slice(), ["agent-1"]);
    assert!(read_resume_handoff(&fx.state_dir).expect("read").is_none());

    let path = fx.state_dir.join(UPDATE_RESUME_HANDOFF_FILE);
    for (from, to) in [
        ("agent-2", "agent-x"),
        ("\"resumed_at_ms\": 9", "\"resumed_at_ms\": null"),
    ] {
        write_resume_handoff(&fx.state_dir, &handoff).expect("rewrite");
        mark_handoff_agent_resumed(&fx.state_dir, "upd-1", "agent-2", 9).expect("mark");
        let genuine = std::fs::read_to_string(&path).expect("read");
        assert!(genuine.contains(from), "{from} not in {genuine}");
        std::fs::write(&path, genuine.replace(from, to)).expect("forge");
        assert!(matches!(
            read_resume_handoff(&fx.state_dir),
            Err(DaemonError::QuarantineRejected(_))
        ));
    }
}

#[tokio::test]
async fn a_foreign_environment_handoff_is_never_resumed() {
    let fx = fixture("foreign");
    let handoff = UpdateResumeHandoff::new("upd-1", "env-other", entries(), 3).expect("handoff");
    write_resume_handoff(&fx.state_dir, &handoff).expect("write");
    let boot = FakeBoot::default();
    assert!(matches!(
        resume_pending_handoff_after_rollback(&fx.state_dir, &boot).await,
        Err(DaemonError::QuarantineRejected(_))
    ));
    assert!(boot.resumed.lock().is_empty());
}

struct TarEntry<'a> {
    name: &'a str,
    typeflag: u8,
    data: &'a [u8],
}

mod archive;
