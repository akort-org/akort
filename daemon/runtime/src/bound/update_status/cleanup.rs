//! What follows a committed cancel: it stops the download that the cancel ended, and deletes files nobody refers to.

use std::path::{Path, PathBuf};
use std::sync::Weak;

use akort_daemon_updater::updater::control::{
    CancelledDownload, DESKTOP_HANDOFF_FILE, DesktopHandoffRecord, PendingDispatchGuard,
    PersistedUpdateState, UpdaterGate, acquire_desktop_handoff_lock, cancel_active_stage,
    effective_overrides, read_committed_state_from_path, read_handoff_marker_locked,
    remove_handoff_file_locked, remove_unreferenced_versions,
};
use akort_daemon_updater::updater::stage::UPDATES_DIR_NAME;

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;

pub(super) struct CancelCleanup {
    pub(super) daemon: Weak<AkortDaemon>,
    pub(super) state_dir: PathBuf,
    pub(super) db_path: PathBuf,
    pub(super) download: CancelledDownload,
    pub(super) target_version: Option<String>,
    pub(super) versions: Vec<String>,
}

impl CancelCleanup {
    /// `committed` is the state once the cancel's transaction ended, if that transaction did commit.
    pub(super) async fn run(
        self,
        committed: Result<Option<PersistedUpdateState>, DaemonError>,
        _dispatch: PendingDispatchGuard,
    ) {
        match committed {
            Ok(Some(_)) => {}
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(%error, "a cancelled download is not cleaned up; the state is unreadable");
                return;
            }
        }
        let gate = effective_overrides(&self.state_dir).cancel_cleanup_gate;
        UpdaterGate::pass(gate.as_ref()).await;

        if cancel_active_stage(&self.state_dir, &self.download).await {
            self.remove_files().await;
        } else {
            let versions = &self.versions;
            tracing::warn!(
                ?versions,
                "a cancelled download did not stop in time; its files stay for the next check"
            );
        }
        self.remove_handoff().await;
    }

    async fn remove_files(&self) {
        let Some(daemon) = self.daemon.upgrade() else {
            return;
        };
        let (state_dir, versions) = (self.state_dir.clone(), self.versions.clone());
        let removed = daemon
            .host(move |tx| remove_unreferenced_versions(tx, &state_dir, &versions))
            .await;
        match removed {
            Ok(Ok(())) => {}
            Ok(Err(rejection)) => {
                tracing::warn!(?rejection, "the files of a cancelled update stay");
            }
            Err(status) => tracing::warn!(%status, "the files of a cancelled update stay"),
        }
    }

    async fn remove_handoff(self) {
        let remove = move || {
            remove_cancelled_handoff(
                &self.state_dir,
                &self.db_path,
                self.target_version.as_deref(),
            )
        };
        match tokio::task::spawn_blocking(remove).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "a cancelled desktop handoff file stays"),
            Err(error) => tracing::warn!(%error, "the cleanup of a desktop handoff failed"),
        }
    }
}

/// Reads the state under the handoff lock, so the file of an Install committed after the cancel is never taken.
fn remove_cancelled_handoff(
    state_dir: &Path,
    db_path: &Path,
    target_version: Option<&str>,
) -> Result<(), DaemonError> {
    let _lock = acquire_desktop_handoff_lock(state_dir)?;
    let pending = read_committed_state_from_path(db_path)?.pending_desktop_handoff;
    let updates_dir = state_dir.join(UPDATES_DIR_NAME);
    // Cancelling everything owes no file a parse, so a corrupt one cannot survive.
    if target_version.is_none() && pending.is_none() {
        return remove_handoff_file_locked(&updates_dir, DESKTOP_HANDOFF_FILE);
    }
    let record: Option<DesktopHandoffRecord> =
        read_handoff_marker_locked(&updates_dir, DESKTOP_HANDOFF_FILE)?;
    let is_stale = record.is_some_and(|record| {
        pending.is_none_or(|pending| pending.update_id != record.update_id)
            && target_version.is_none_or(|version| record.version == version)
    });
    if is_stale {
        remove_handoff_file_locked(&updates_dir, DESKTOP_HANDOFF_FILE)?;
    }
    Ok(())
}
