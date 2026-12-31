//! One identity per background download: a saved attempt, the task that lives for it, and its one end.

use std::path::Path;
use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::{
    CandidateIdentity, PersistedCandidate, PersistedProgress, PersistedUpdateState, UpdaterRuntime,
    claim::InPlace,
    ownership::{Owners, Party, Subject, may_touch},
    read_persisted_state,
    runtime::mark_begun,
    runtime_for,
    staged_files::let_go_of_replaced,
};
use crate::error::{DaemonError, Rejection, issue};
use crate::storage::{self, Tx};
use crate::updater::outcome::{UpdateOutcome, refuse_unsaved, store_update_state};

const STAGE_ATTEMPT_META_KEY: &str = "updater.stage_attempt";

/// One background download. It is saved exactly as long as the phase is `Staging` and it may still end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[doc(hidden)]
pub struct StageAttempt {
    #[doc(hidden)]
    pub attempt_id: String,
    #[doc(hidden)]
    pub candidate: CandidateIdentity,
    #[doc(hidden)]
    pub cancel_epoch: u64,
}

/// How a background download ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum StageEnd {
    /// The verified file is in place, written by the holder of the slot that reports this.
    Staged,
    Failed(String),
    /// Nobody wants it any more; this is no failure and no event.
    GivenUp,
}

/// The attempt the phase `Staging` belongs to, if any.
#[doc(hidden)]
pub fn read_stage_attempt(sql: &Connection) -> Result<Option<StageAttempt>, DaemonError> {
    let Some(raw) = storage::read_meta(sql, STAGE_ATTEMPT_META_KEY)? else {
        return Ok(None);
    };
    match serde_json::from_str(&raw) {
        Ok(attempt) => Ok(Some(attempt)),
        Err(error) => {
            tracing::error!(%error, "{STAGE_ATTEMPT_META_KEY} does not decode; its download counts as unknown");
            Ok(None)
        }
    }
}

/// An attempt never outlives the phase `Staging`, whoever saves the next one.
pub(super) fn drop_ended_attempt(
    sql: &Connection,
    state: &PersistedUpdateState,
) -> Result<(), DaemonError> {
    if state.phase != v1::UpdatePhase::Staging as i32 {
        let delete = "DELETE FROM meta WHERE key = ?1";
        sql.execute(delete, params![STAGE_ATTEMPT_META_KEY])?;
    }
    Ok(())
}

/// Saves `state` as `Staging` with a new attempt for `candidate`; the guard goes to the task that will end it.
pub(super) fn arm_stage_attempt(
    tx: &mut Tx,
    state_dir: &Path,
    state: &mut PersistedUpdateState,
    candidate: &PersistedCandidate,
) -> Result<(StageAttempt, LiveAttempt), Rejection> {
    let_go_of_replaced(state, &candidate.identity(), false);
    let progress = PersistedProgress {
        downloaded_bytes: 0,
        total_bytes: candidate.size_bytes,
    };
    let version = Some(candidate.version.as_str());
    state.claim(v1::UpdatePhase::Staging, version, Some(progress), None);
    let attempt = StageAttempt {
        attempt_id: uuid::Uuid::now_v7().to_string(),
        candidate: candidate.identity(),
        cancel_epoch: state.cancel_epoch,
    };
    store_update_state(tx, state)?;
    serde_json::to_string(&attempt)
        .map_err(DaemonError::from)
        .and_then(|encoded| storage::set_meta(tx.sql, STAGE_ATTEMPT_META_KEY, &encoded))
        .map_err(|error| refuse_unsaved("save a download attempt", error))?;
    let live = LiveAttempt::register(state_dir, &attempt.attempt_id);
    Ok((attempt, live))
}

/// The state if `attempt` may still start or end: nothing it was armed for has changed since.
fn state_of_current(
    tx: &Tx,
    state_dir: &Path,
    attempt: &StageAttempt,
) -> Result<Option<PersistedUpdateState>, Rejection> {
    let state = read_persisted_state(tx.sql).map_err(|_| issue(IssueCode::GateBlocked))?;
    let owners = Owners::read(tx.sql, state_dir, &state)
        .map_err(|error| refuse_unsaved("read the download attempt", error))?;
    let is_current = may_touch(&Party::Attempt(attempt), &Subject::State(&owners)).is_ok();
    drop(owners);
    Ok(is_current.then_some(state))
}

/// Whether the holder of the slot may start `attempt`; if auto-stage is off by now, this ends it as `Available`.
#[doc(hidden)]
pub fn begin_stage_attempt(
    tx: &mut Tx,
    state_dir: &Path,
    attempt: &StageAttempt,
) -> Result<bool, Rejection> {
    let Some(state) = state_of_current(tx, state_dir, attempt)? else {
        return Ok(false);
    };
    if state.policy.auto_stage {
        mark_begun(state_dir, &attempt.candidate);
        return Ok(true);
    }
    end_stage_attempt(tx, state_dir, attempt, StageEnd::GivenUp)?;
    Ok(false)
}

/// Ends `attempt`, with its outcome if it failed; false when it is late, and then nothing changes.
#[doc(hidden)]
pub fn end_stage_attempt(
    tx: &mut Tx,
    state_dir: &Path,
    attempt: &StageAttempt,
    end: StageEnd,
) -> Result<bool, Rejection> {
    let Some(mut state) = state_of_current(tx, state_dir, attempt)? else {
        return Ok(false);
    };
    let (id, version) = (&attempt.attempt_id, &attempt.candidate.version);
    match end {
        StageEnd::Staged => {
            let candidate = state.available.as_ref();
            match candidate.and_then(|candidate| InPlace::of(state_dir, candidate)) {
                Some(in_place) => state.claim_staged(in_place),
                None => {
                    tracing::error!(attempt_id = %id, %version, "the files of a finished download are gone");
                    state.claim(v1::UpdatePhase::Available, Some(version), None, None);
                }
            }
        }
        StageEnd::Failed(error) => {
            state.claim(v1::UpdatePhase::Failed, Some(version), None, Some(error));
            UpdateOutcome::of_failed_download(id, version, tx.now.timestamp_millis())
                .save(tx.sql)
                .map_err(|error| refuse_unsaved("save the outcome of a download", error))?;
        }
        StageEnd::GivenUp => state.claim(v1::UpdatePhase::Available, Some(version), None, None),
    }
    state.revision += 1;
    store_update_state(tx, &state)?;
    Ok(true)
}

/// Marks an attempt as having a task, from its arming until that task is done.
#[doc(hidden)]
pub struct LiveAttempt {
    runtime: Arc<UpdaterRuntime>,
    attempt_id: String,
    done_tx: watch::Sender<bool>,
}

impl LiveAttempt {
    fn register(state_dir: &Path, attempt_id: &str) -> Self {
        let runtime = runtime_for(state_dir);
        let (done_tx, done_rx) = watch::channel(false);
        let mut inner = runtime.inner.lock();
        inner.live_attempts.insert(attempt_id.to_owned(), done_rx);
        drop(inner);
        Self {
            runtime,
            attempt_id: attempt_id.to_owned(),
            done_tx,
        }
    }
}

impl Drop for LiveAttempt {
    fn drop(&mut self) {
        let mut inner = self.runtime.inner.lock();
        inner.live_attempts.remove(&self.attempt_id);
        drop(inner);
        let _ = self.done_tx.send(true);
    }
}
