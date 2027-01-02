use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::error::DaemonError;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_updater::updater::activate::{
    ImageCheck, InstallFence, check_installed_image, read_install_journal,
};

use super::tray_host::TrayHandle;

type HookFuture<'a, T> = akort_daemon_updater::updater::activate::HookFuture<'a, T>;
type ResumeEntry = akort_daemon_kernel::storage::UpdateResumeEntry;

/// The installed akortd this process runs as, with its hold on the install folder.
pub(super) struct Installed {
    /// Read at startup; `current_exe()` after a swap names an unlinked inode.
    pub(super) path: PathBuf,
    /// Shared by this process's updates: a second fence would wait for the locks this one holds.
    pub(super) fence: Arc<InstallFence>,
}

pub(super) enum InstallStart {
    Continue(Installed),
    /// Another image is installed by now; the folder is released so that image can enter it.
    Reexecute {
        count: u32,
    },
}

/// Whether the folder of this binary holds the journal of an update; one that cannot be read counts, so that entering names it.
pub(super) fn has_unsettled_update(path: &std::path::Path) -> bool {
    path.parent()
        .is_some_and(|dir| !matches!(read_install_journal(dir), Ok(None)))
}

/// Boot steps 1 to 4: settles an interrupted update, holds the folder and compares images. Blocks for up to 40 s.
pub(super) fn enter_installation(
    path: PathBuf,
    own_id: &str,
    reexecs: Option<&OsStr>,
) -> Result<InstallStart, DaemonError> {
    let fence = InstallFence::enter(&path)?;
    Ok(match check_installed_image(&path, own_id, reexecs)? {
        ImageCheck::Current => InstallStart::Continue(Installed { path, fence }),
        ImageCheck::Reexecute { count } => InstallStart::Reexecute { count },
    })
}

/// The live daemon's side of an activation: a two-phase stop (drain, then release) shared with `run`.
pub(super) struct UpdateRuntime {
    pub(super) daemon: Arc<AkortDaemon>,
    hibernator: Arc<akort_daemon_harness::hibernation::Hibernator>,
    pub(super) stop: Arc<tokio::sync::watch::Sender<bool>>,
    pub(super) installed: Installed,
    /// Set by SIGTERM / Ctrl-C: the operator asked akortd to stop, so no activation outcome restarts it.
    operator_shutdown: Arc<std::sync::atomic::AtomicBool>,
    activating: std::sync::atomic::AtomicBool,
    drain_grace: std::sync::Mutex<Option<Duration>>,
    pub(super) drained: tokio::sync::watch::Sender<bool>,
    pub(super) release: tokio::sync::watch::Sender<bool>,
    pub(super) released: tokio::sync::watch::Sender<bool>,
    restart: std::sync::Mutex<Option<PathBuf>>,
    pub(super) tray: Option<TrayHandle>,
}

impl UpdateRuntime {
    pub(super) fn new(
        daemon: Arc<AkortDaemon>,
        hibernator: Arc<akort_daemon_harness::hibernation::Hibernator>,
        stop: Arc<tokio::sync::watch::Sender<bool>>,
        installed: Installed,
        operator_shutdown: Arc<std::sync::atomic::AtomicBool>,
        tray: Option<TrayHandle>,
    ) -> Self {
        Self {
            daemon,
            hibernator,
            stop,
            installed,
            operator_shutdown,
            activating: std::sync::atomic::AtomicBool::new(false),
            drain_grace: std::sync::Mutex::new(None),
            drained: tokio::sync::watch::channel(false).0,
            release: tokio::sync::watch::channel(false).0,
            released: tokio::sync::watch::channel(false).0,
            restart: std::sync::Mutex::new(None),
            tray,
        }
    }

    pub(super) fn activating(&self) -> bool {
        self.activating.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Whether this stop is meant to end in a re-exec.
    pub(super) fn restarting(&self) -> bool {
        self.activating()
            || self
                .restart
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
    }

    pub(super) fn drain_grace(&self) -> Option<Duration> {
        *self
            .drain_grace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn show_updating(&self) {
        if let Some(tray) = &self.tray {
            tray.updating();
        }
    }

    fn request_restart(&self, binary: PathBuf) {
        self.show_updating();
        *self
            .restart
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(binary);
    }

    /// The binary to re-exec once `run` released the state dir; none once the operator asked akortd to stop.
    pub(super) fn take_restart(&self) -> Option<PathBuf> {
        let requested = self
            .restart
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if self
            .operator_shutdown
            .load(std::sync::atomic::Ordering::Acquire)
        {
            if let Some(binary) = requested {
                tracing::info!(binary = %binary.display(), "operator shutdown requested during the update; not restarting");
            }
            return None;
        }
        requested
    }

    #[cfg(unix)]
    pub(super) fn should_sweep_shims_on_stop(&self, restart: Option<&std::path::Path>) -> bool {
        self.operator_shutdown
            .load(std::sync::atomic::Ordering::Acquire)
            && restart.is_none()
            && !self.activating()
    }

    /// Lets in-flight per-session turns finish (`WaitActiveTurns` only), skipping reconnectable hosted turns.
    pub(super) async fn hibernate_for_update(
        &self,
        mode: akort_proto::v1::UpdateDrainMode,
        candidates: &akort_daemon_runtime::daemon::UpdateResumeCandidates,
        deadline: tokio::time::Instant,
    ) {
        let per_session_agents: std::collections::BTreeSet<String> = candidates
            .per_session
            .iter()
            .map(|key| key.agent_id.clone())
            .collect();
        if mode != akort_proto::v1::UpdateDrainMode::HibernateNow
            && !per_session_agents.is_empty()
            && !self
                .daemon
                .wait_turns_settled(&per_session_agents, deadline)
                .await
        {
            tracing::warn!("active turns outlived the update drain grace; hibernating anyway");
        }
        for key in &candidates.per_session {
            if let Err(error) = self.hibernator.hibernate(key).await {
                tracing::warn!(agent_id = %key.agent_id, %error, "session not hibernated for the update; it is not resumed");
            }
        }
    }
}

pub(super) async fn wait_true(mut rx: tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|value| *value).await;
}

impl akort_daemon_updater::updater::activate::ActivationRuntimeHooks for UpdateRuntime {
    fn close_admission(&self) -> HookFuture<'_, ()> {
        self.activating
            .store(true, std::sync::atomic::Ordering::Release);
        self.show_updating();
        self.daemon.set_draining_for_update(true);
        self.hibernator.close_admission();
        Box::pin(async { Ok(()) })
    }

    fn drain(
        &self,
        mode: akort_proto::v1::UpdateDrainMode,
        grace: Duration,
    ) -> HookFuture<'_, Vec<ResumeEntry>> {
        Box::pin(async move {
            let deadline = tokio::time::Instant::now() + grace;
            let candidates = self.daemon.collect_update_resume_candidates().await?;
            self.hibernate_for_update(mode, &candidates, deadline).await;
            let entries = self.daemon.resume_entries_after_drain(&candidates).await?;
            // Turns are settled and sessions checkpointed, so shutdown only waits out what is left of the grace.
            *self
                .drain_grace
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(deadline.saturating_duration_since(tokio::time::Instant::now()));
            self.stop.send_replace(true);
            wait_true(self.drained.subscribe()).await;
            Ok(entries)
        })
    }

    fn record_resume_list<'a>(
        &'a self,
        update_id: &'a str,
        entries: &'a [ResumeEntry],
    ) -> HookFuture<'a, ()> {
        Box::pin(self.daemon.record_update_resume_entries(update_id, entries))
    }

    fn release_runtime(&self) -> HookFuture<'_, ()> {
        Box::pin(async move {
            self.release.send_replace(true);
            wait_true(self.released.subscribe()).await;
            Ok(())
        })
    }

    fn launch_committed_candidate<'a>(
        &'a self,
        binary: &'a std::path::Path,
        _state_dir: &'a std::path::Path,
    ) -> HookFuture<'a, ()> {
        self.request_restart(binary.to_path_buf());
        Box::pin(async { Ok(()) })
    }

    fn resume_after_rollback(&self, _runtime_released: bool) -> HookFuture<'_, ()> {
        Box::pin(async move {
            // Admission and dispatch were closed for good, so the restored binary restarts and resumes from the handoff.
            self.request_restart(self.installed.path.clone());
            self.stop.send_replace(true);
            Ok(())
        })
    }

    fn current_binary_path(&self) -> Result<PathBuf, DaemonError> {
        Ok(self.installed.path.clone())
    }

    fn install_fence(&self) -> Result<Arc<InstallFence>, DaemonError> {
        Ok(self.installed.fence.clone())
    }

    fn start_args(&self) -> Vec<OsString> {
        super::start_args().collect()
    }
}

/// The binary a boot-time rollback restored and must relaunch: the recorded install path, never `current_exe()`.
pub(super) fn rolled_back_relaunch(
    recovery: &akort_daemon_updater::updater::activate::BootRecovery,
) -> Option<PathBuf> {
    match recovery {
        akort_daemon_updater::updater::activate::BootRecovery::RolledBack {
            state,
            relaunch_required: true,
        } => Some(state.current_binary_path.clone()),
        _ => None,
    }
}

/// Finishes a committed activation or a post-rollback resume once the Store is open and boot reconciled.
pub(super) struct BootResume {
    pub(super) daemon: Arc<AkortDaemon>,
    pub(super) hibernator: Arc<akort_daemon_harness::hibernation::Hibernator>,
}

impl akort_daemon_updater::updater::activate::BootRecoveryHooks for BootResume {
    fn import_handoff<'a>(
        &'a self,
        handoff: &'a akort_daemon_updater::updater::activate::UpdateResumeHandoff,
        activation_committed_at_ms: i64,
    ) -> HookFuture<'a, usize> {
        Box::pin(self.daemon.import_update_resume_handoff(
            &handoff.update_id,
            &handoff.entries,
            Some(activation_committed_at_ms),
        ))
    }

    fn pending_resumes<'a>(&'a self, update_id: &'a str) -> HookFuture<'a, Vec<ResumeEntry>> {
        Box::pin(self.daemon.list_pending_update_resume_agents(update_id))
    }

    /// Wakes every parked session of the agent; anything short of a live session leaves the entry pending.
    fn resume_agent<'a>(&'a self, entry: &'a ResumeEntry) -> HookFuture<'a, ()> {
        use akort_daemon_harness::hibernation::WakeOutcome;
        use akort_daemon_kernel::session::HandleState;
        use akort_daemon_mission::harness::session_store;
        Box::pin(async move {
            let failed = |reason: String| {
                akort_daemon_kernel::error::DaemonError::Invalid(format!(
                    "resume of agent {} failed: {reason}",
                    entry.agent_id
                ))
            };
            let agent_id = entry.agent_id.clone();
            let handles = self
                .daemon
                .query_ledger(move |sql| {
                    session_store::list_for_agent(sql, &agent_id).map_err(|error| {
                        akort_daemon_kernel::error::DaemonError::Invalid(error.to_string())
                    })
                })
                .await
                .map_err(|status| failed(status.message().to_owned()))?;
            for handle in handles.iter().filter(|handle| {
                matches!(
                    handle.state,
                    HandleState::Hibernated | HandleState::RecoveryHold
                )
            }) {
                match self.hibernator.wake(&handle.key).await {
                    Ok(WakeOutcome::Resumed { .. } | WakeOutcome::AlreadyWarm) => {}
                    Ok(outcome) => return Err(failed(format!("wake ended {outcome:?}"))),
                    Err(error) => return Err(failed(error.to_string())),
                }
            }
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
        outcome: akort_daemon_updater::updater::control::DaemonActivationOutcome,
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
