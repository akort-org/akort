//! The predecessor's side of an activation and the booting daemon's side of its recovery.

use std::collections::HashMap;
use std::ffi::OsString;

use rusqlite::config::DbConfig;

use super::*;

/// Migrates and writes as a later release would while booting, and leaves all of it in the WAL, as a crash would.
pub(super) fn leave_candidate_wal(state_dir: &Path) -> Result<(), DaemonError> {
    let db = state_dir.join(DATABASE_FILE);
    let conn = Connection::open(&db)?;
    conn.pragma_update(None, "wal_autocheckpoint", 0)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    apply_later_migration(&conn)?;
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, '1')",
        params![CANDIDATE_WRITE_KEY],
    )?;
    drop(conn);
    assert_eq!(schema_of(&db), LATER_SCHEMA_VERSION, "through the WAL");
    assert_eq!(main_file_schema(&db), LATEST_SCHEMA_VERSION, "main file");
    Ok(())
}

/// Folds the candidate's WAL into the main file, as a clean close would.
fn checkpoint(db: &Path) {
    raw(db)
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .expect("checkpoint");
    assert_eq!(main_file_schema(db), LATER_SCHEMA_VERSION, "main file");
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Preflight {
    Pass,
    /// A later release migrated the database and passed, leaving its WAL behind.
    PassLeavingWal,
    FailAfterMigration,
    /// As `FailAfterMigration`, but the migration already reached the main database file.
    FailAfterCheckpoint,
    /// A later release migrated the database and then refused it, as the real `akortd` does.
    RefuseAfterMigration,
}

/// The predecessor's runtime: drains the real daemon when it has one, then runs the real `akortd --update-preflight`.
pub(super) struct LiveHooks {
    daemon: Mutex<Option<Arc<AkortDaemon>>>,
    binary: PathBuf,
    preflight: Preflight,
    /// The new `akortd`, which must be in place when it is launched.
    candidate: Vec<u8>,
    faults: HashMap<ActivationFaultPoint, FaultAction>,
    probes: HashMap<ActivationFaultPoint, Box<dyn Fn() + Send + Sync>>,
    fence: Option<Arc<InstallFence>>,
    start_args: Vec<OsString>,
    calls: Mutex<Vec<String>>,
    pub(super) snapshot_sha256: Mutex<Option<String>>,
}

impl LiveHooks {
    pub(super) fn new(
        fx: &Fixture,
        daemon: Option<Arc<AkortDaemon>>,
        preflight: Preflight,
    ) -> Self {
        Self {
            daemon: Mutex::new(daemon),
            binary: fx.binary.clone(),
            preflight,
            candidate: fx.new.akortd().to_vec(),
            faults: HashMap::new(),
            probes: HashMap::new(),
            fence: None,
            start_args: Vec::new(),
            calls: Mutex::new(Vec::new()),
            snapshot_sha256: Mutex::new(None),
        }
    }

    pub(super) fn with_fault(mut self, point: ActivationFaultPoint, action: FaultAction) -> Self {
        self.faults.insert(point, action);
        self
    }

    /// Runs `probe` when the activation reaches `point`, before that point's fault.
    pub(super) fn with_probe(
        mut self,
        point: ActivationFaultPoint,
        probe: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.probes.insert(point, Box::new(probe));
        self
    }

    /// The locks a daemon took at boot; dropping these hooks and every other clone ends its process.
    pub(super) fn with_fence(mut self, fence: Arc<InstallFence>) -> Self {
        self.fence = Some(fence);
        self
    }

    /// What the running akortd was started with.
    pub(super) fn with_start_args<A: Into<OsString>>(
        mut self,
        args: impl IntoIterator<Item = A>,
    ) -> Self {
        self.start_args = args.into_iter().map(Into::into).collect();
        self
    }

    fn call(&self, name: impl Into<String>) {
        self.calls.lock().push(name.into());
    }

    pub(super) fn calls(&self) -> Vec<String> {
        self.calls.lock().clone()
    }
}

impl ActivationRuntimeHooks for LiveHooks {
    fn close_admission(&self) -> HookFuture<'_, ()> {
        let daemon = self.daemon.lock().clone();
        Box::pin(async move {
            match daemon {
                Some(daemon) => {
                    daemon.set_draining_for_update(true);
                    let refused = daemon
                        .submit(&Actor::owner(), v1::UpsertProjectRequest::default())
                        .await
                        .expect_err("a draining daemon admits no new work");
                    assert_eq!(refused.code(), tonic::Code::Unavailable);
                    self.call("close_admission:refusing");
                }
                None => self.call("close_admission"),
            }
            Ok(())
        })
    }

    fn drain(
        &self,
        mode: v1::UpdateDrainMode,
        _grace: Duration,
    ) -> HookFuture<'_, Vec<UpdateResumeEntry>> {
        self.call(format!("drain:{mode:?}"));
        let daemon = self.daemon.lock().clone();
        Box::pin(async move {
            match daemon {
                Some(daemon) => {
                    let candidates = daemon.collect_update_resume_candidates().await?;
                    assert!(
                        !candidates.agent_ids().contains("agent-parked"),
                        "a session parked before the update is not its to resume"
                    );
                    hibernate_per_session(&daemon.state_dir().join(DATABASE_FILE), &candidates);
                    daemon.resume_entries_after_drain(&candidates).await
                }
                None => Ok(fixed_entries()),
            }
        })
    }

    fn record_resume_list<'a>(
        &'a self,
        update_id: &'a str,
        entries: &'a [UpdateResumeEntry],
    ) -> HookFuture<'a, ()> {
        self.call(format!("record:{}", entries.len()));
        let daemon = self.daemon.lock().clone();
        Box::pin(async move {
            match daemon {
                Some(daemon) => {
                    daemon
                        .record_update_resume_entries(update_id, entries)
                        .await
                }
                None => Ok(()),
            }
        })
    }

    fn release_runtime(&self) -> HookFuture<'_, ()> {
        self.call("release");
        if let Some(daemon) = self.daemon.lock().take() {
            shutdown(daemon);
        }
        Box::pin(async { Ok(()) })
    }

    fn launch_committed_candidate<'a>(
        &'a self,
        binary: &'a Path,
        state_dir: &'a Path,
    ) -> HookFuture<'a, ()> {
        self.call("launch");
        Box::pin(async move {
            let lock = read_update_lock_state(state_dir)?.expect("lock state");
            assert!(
                lock.activation_committed,
                "launch only after the commit point"
            );
            assert_eq!(std::fs::read(binary)?, self.candidate);
            Ok(())
        })
    }

    fn resume_after_rollback(&self, runtime_released: bool) -> HookFuture<'_, ()> {
        self.call(format!("resume_after_rollback:{runtime_released}"));
        Box::pin(async { Ok(()) })
    }

    fn current_binary_path(&self) -> Result<PathBuf, DaemonError> {
        Ok(self.binary.clone())
    }

    fn install_fence(&self) -> Result<Arc<InstallFence>, DaemonError> {
        match &self.fence {
            Some(fence) => Ok(fence.clone()),
            None => InstallFence::for_binary(&self.binary),
        }
    }

    fn start_args(&self) -> Vec<OsString> {
        self.start_args.clone()
    }

    fn run_candidate_preflight<'a>(
        &'a self,
        candidate: &'a Path,
        state_dir: &'a Path,
        update_id: &'a str,
    ) -> HookFuture<'a, ()> {
        self.call("preflight");
        Box::pin(async move {
            let db = state_dir.join(DATABASE_FILE);
            let lock = read_update_lock_state(state_dir)?.expect("lock held during preflight");
            assert!(
                !lock.activation_committed,
                "preflight runs before the commit point"
            );
            assert_eq!(lock.phase, UpdateLockPhase::Preflight);
            assert_eq!(lock.update_id, update_id);
            let journal = read_install_journal(candidate.parent().expect("bin dir"))?
                .expect("the swap is journaled");
            assert_eq!(journal.phase, BundlePhase::Swapping);
            assert_eq!(journal.update_id, update_id);
            let snapshot = lock.pre_update_db_sha256.clone().expect("snapshot first");
            assert_eq!(
                sha256_file_hex(&state_dir.join(PRE_UPDATE_DB_FILE))?,
                snapshot
            );
            let handoff = read_resume_handoff(state_dir)?.expect("handoff before the swap");
            assert_eq!(
                handoff.pre_update_db_sha256.as_deref(),
                Some(snapshot.as_str())
            );
            assert_eq!(
                lock.handoff_sha256.as_deref(),
                Some(handoff.integrity_sha256.as_str())
            );
            *self.snapshot_sha256.lock() = Some(snapshot);
            let files = listing(state_dir);
            let session_token = std::fs::read(state_dir.join(SESSION_TOKEN_FILE)).ok();
            let receipts = count(&db, "SELECT COUNT(*) FROM receipts");
            let ran =
                spawn_candidate_preflight(candidate, state_dir, update_id, &self.start_args())
                    .await;
            if self.preflight == Preflight::RefuseAfterMigration {
                leave_candidate_wal(state_dir)?;
                return Err(ran.expect_err("the real akortd refuses the database"));
            }
            ran?;
            assert_eq!(
                listing(state_dir),
                with_state_lock(files),
                "preflight creates no file"
            );
            assert_eq!(
                std::fs::read(state_dir.join(SESSION_TOKEN_FILE)).ok(),
                session_token,
                "preflight never writes session.token"
            );
            assert_no_runtime_artifacts(state_dir);
            assert_eq!(
                count(&db, "SELECT COUNT(*) FROM receipts"),
                receipts,
                "no receipt acks"
            );
            assert_eq!(
                i64::from(storage::schema_version(&db)?),
                LATEST_SCHEMA_VERSION
            );
            if self.preflight != Preflight::Pass {
                leave_candidate_wal(state_dir)?;
            }
            if self.preflight == Preflight::FailAfterCheckpoint {
                checkpoint(&db);
            }
            if matches!(
                self.preflight,
                Preflight::FailAfterMigration | Preflight::FailAfterCheckpoint
            ) {
                return Err(DaemonError::Invalid(
                    "candidate health check failed after migration".into(),
                ));
            }
            Ok(())
        })
    }

    fn fault(&self, point: ActivationFaultPoint) -> FaultAction {
        if let Some(probe) = self.probes.get(&point) {
            probe();
        }
        self.faults
            .get(&point)
            .cloned()
            .unwrap_or(FaultAction::Continue)
    }
}

/// Runs a whole update on a thread and runtime of its own, as another process or a synchronous hook would.
pub(super) fn run_apart(plan: &ActivationPlan, hooks: &LiveHooks) -> Result<(), DaemonError> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime")
                    .block_on(run_activation(plan, hooks))
            })
            .join()
            .expect("the update does not panic")
    })
}

/// The booting daemon's side of recovery, backed by the real Store.
pub(super) struct BootHooks {
    daemon: Arc<AkortDaemon>,
    crash_on: Option<&'static str>,
    resumed: Mutex<Vec<String>>,
}

impl BootHooks {
    pub(super) fn new(daemon: Arc<AkortDaemon>) -> Self {
        Self {
            daemon,
            crash_on: None,
            resumed: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn crashing_on(daemon: Arc<AkortDaemon>, agent_id: &'static str) -> Self {
        Self {
            crash_on: Some(agent_id),
            ..Self::new(daemon)
        }
    }

    pub(super) fn resumed(&self) -> Vec<String> {
        self.resumed.lock().clone()
    }
}

impl BootRecoveryHooks for BootHooks {
    fn import_handoff<'a>(
        &'a self,
        handoff: &'a UpdateResumeHandoff,
        activation_committed_at_ms: i64,
    ) -> HookFuture<'a, usize> {
        Box::pin(async move {
            self.daemon
                .import_update_resume_handoff(
                    &handoff.update_id,
                    &handoff.entries,
                    Some(activation_committed_at_ms),
                )
                .await
        })
    }

    fn pending_resumes<'a>(&'a self, update_id: &'a str) -> HookFuture<'a, Vec<UpdateResumeEntry>> {
        Box::pin(async move {
            self.daemon
                .list_pending_update_resume_agents(update_id)
                .await
        })
    }

    fn resume_agent<'a>(&'a self, entry: &'a UpdateResumeEntry) -> HookFuture<'a, ()> {
        Box::pin(async move {
            if self.crash_on == Some(entry.agent_id.as_str()) {
                return Err(DaemonError::Invalid(format!(
                    "crashed while resuming {}",
                    entry.agent_id
                )));
            }
            self.resumed.lock().push(entry.agent_id.clone());
            Ok(())
        })
    }

    fn mark_resumed_in_store<'a>(
        &'a self,
        update_id: &'a str,
        agent_id: &'a str,
    ) -> HookFuture<'a, ()> {
        Box::pin(async move {
            self.daemon
                .complete_update_agent_resume(update_id, agent_id)
                .await
                .map(drop)
        })
    }

    fn record_outcome<'a>(
        &'a self,
        update_id: &'a str,
        outcome: DaemonActivationOutcome,
        error: Option<&'a str>,
    ) -> HookFuture<'a, ()> {
        Box::pin(async move {
            self.daemon
                .record_daemon_activation_outcome(update_id, outcome, error.map(str::to_owned))
                .await
                .map(drop)
        })
    }
}
