//! The task behind one background download: it waits for the slot, downloads, and saves the one end of its attempt.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use akort_daemon_updater::updater::control::{
    DownloadBy, LiveAttempt, PendingDispatchGuard, StageAttempt, StageEnd, UpdaterGate,
    UpdaterRuntimeOverrides, begin_stage_attempt, end_stage_attempt, stage_policy_for,
    try_begin_stage, wait_for_shutdown,
};
use akort_daemon_updater::updater::manifest::VerifiedManifest;
use akort_daemon_updater::updater::stage::{StageOutcome, stage_background_if_enabled};
use akort_proto::v1::IssueCode;
use tokio::sync::watch;

use crate::clock::Clock;
use crate::daemon::AkortDaemon;
use crate::error::{Rejection, issue};
use crate::storage::Tx;

const SAVE_TRIES: usize = 3;

pub(super) struct BackgroundStage {
    /// Weak, so that a download never delays the end of its daemon.
    pub(super) daemon: Weak<AkortDaemon>,
    pub(super) state_dir: PathBuf,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) shutdown_rx: watch::Receiver<bool>,
    pub(super) attempt: StageAttempt,
    pub(super) verified: Box<VerifiedManifest>,
    pub(super) overrides: Box<UpdaterRuntimeOverrides>,
}

impl BackgroundStage {
    /// Every way out saves an end, except a shutdown, which boot settles, and an attempt that is no longer current.
    pub(super) async fn run(mut self, _live: LiveAttempt, dispatch: PendingDispatchGuard) {
        let mut dispatch = Some(dispatch);
        let (_slot, progress_tx, mut cancel_rx) = loop {
            let identity = self.attempt.candidate.clone();
            let by = DownloadBy::Attempt(self.attempt.attempt_id.clone());
            match try_begin_stage(&self.state_dir, identity, by) {
                Ok(lease) => break lease,
                Err(mut taken) => {
                    // No other command may wait for a wait.
                    drop(dispatch.take());
                    tokio::select! {
                        _ = taken.done_rx.wait_for(|done| *done) => {}
                        _ = wait_for_shutdown(&mut self.shutdown_rx) => return,
                    }
                }
            }
        };
        drop(dispatch);

        // Read only now: a cancel saved before is seen here, and one saved later finds this attempt in the slot.
        let (state_dir, attempt) = (self.state_dir.clone(), self.attempt.clone());
        let begin = move |tx: &mut Tx| begin_stage_attempt(tx, &state_dir, &attempt);
        if self.save("start a background download", begin).await != Some(true) {
            return;
        }

        let policy = stage_policy_for(&self.overrides, true);
        let now_ms = self.clock.now().timestamp_millis();
        let outcome = tokio::select! {
            outcome = stage_background_if_enabled(
                &self.state_dir,
                &self.verified,
                &policy,
                now_ms,
                Some(&progress_tx),
                Some(&mut cancel_rx),
            ) => outcome,
            _ = wait_for_shutdown(&mut self.shutdown_rx) => return,
        };
        let end = match outcome {
            Ok(StageOutcome::Staged(_)) => StageEnd::Staged,
            Ok(StageOutcome::OptedOut) => StageEnd::GivenUp,
            Err(_) if *cancel_rx.borrow() => StageEnd::GivenUp,
            Err(error) => StageEnd::Failed(error.to_string()),
        };
        let state_dir = self.state_dir.clone();
        let (attempt, failing) = (
            self.attempt.clone(),
            self.overrides.failing_stage_ends.clone(),
        );
        let save = move |tx: &mut Tx| {
            let take = |left: usize| left.checked_sub(1);
            if let Some(left) = &failing
                && left
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, take)
                    .is_ok()
            {
                return Err(issue(IssueCode::GateBlocked));
            }
            end_stage_attempt(tx, &state_dir, &attempt, end.clone())
        };
        if self.save("end a background download", save).await == Some(false) {
            let attempt_id = &self.attempt.attempt_id;
            tracing::info!(%attempt_id, "a background download ended late; its result changes nothing");
        }
        UpdaterGate::pass(self.overrides.stage_ended_gate.as_ref()).await;
    }

    /// Runs `op` in a host transaction, at most [`SAVE_TRIES`] times; `None` leaves the attempt behind.
    async fn save<R: Send + 'static>(
        &self,
        what: &'static str,
        op: impl Fn(&mut Tx) -> Result<R, Rejection> + Clone + Send + 'static,
    ) -> Option<R> {
        let attempt_id = &self.attempt.attempt_id;
        for try_number in 1..=SAVE_TRIES {
            if *self.shutdown_rx.borrow() {
                return None;
            }
            let daemon = self.daemon.upgrade()?;
            let error = match daemon.host(op.clone()).await {
                Ok(Ok(saved)) => return Some(saved),
                Ok(Err(rejection)) => format!("{rejection:?}"),
                Err(status) => status.message().to_owned(),
            };
            tracing::warn!(what, %attempt_id, try_number, %error, "a download attempt could not be saved");
        }
        tracing::error!(what, %attempt_id, "a download attempt is left behind; the next check or start settles it");
        None
    }
}
