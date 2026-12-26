//! What a failed launch or a dead runtime means for its session: said in the log and the thread, and never retried in silence.

use std::sync::atomic::Ordering;
use std::time::Duration;

use super::{HibernationError, Hibernator, failed_unstarted, proves_not_started};
use crate::containment::ScopeJoin;
use crate::harness::pool::{PoolError, SessionKey, redact_bearers};
use crate::harness::session_store::{self as store, HandleState, StoreError};
use crate::storage::Tx;

/// How long one session's launches may keep failing before a runtime exists; then the message that asked for it fails.
pub const LAUNCH_RETRY_WINDOW: Duration = Duration::from_secs(10);

/// Settles what a failed launch proves: `true` with an error that says so, or `false` with one that never claims it.
pub(super) fn classify(join: Option<&ScopeJoin>, error: PoolError) -> (bool, PoolError) {
    let unstarted = failed_unstarted(join, &error);
    let error = match error {
        PoolError::NeverRan(reason) if !unstarted => PoolError::Launch(reason),
        error if unstarted && !proves_not_started(&error) => {
            PoolError::LaunchRefused(error.to_string())
        }
        error => error,
    };
    (unstarted, error)
}

/// Holds `key` and says so in its thread, in the tx that takes the hold.
pub(super) fn hold_and_report(
    tx: &mut Tx,
    key: &SessionKey,
    fence: store::Fence,
    reason: &str,
) -> Result<store::SessionHandle, StoreError> {
    let held = store::hold_for_recovery(tx, key, fence)?;
    report_hold(tx, key, reason)?;
    Ok(held)
}

pub(super) fn report_hold(tx: &mut Tx, key: &SessionKey, reason: &str) -> Result<(), StoreError> {
    crate::mission::delivery::mark_held(tx, &key.agent_id, &redact_bearers(reason))
        .map_err(|rejection| StoreError::Effect(format!("held marker: {rejection:?}")))
}

impl Hibernator {
    pub fn with_launch_retry_window(mut self, window: Duration) -> Self {
        self.launch_retry_window = window;
        self
    }

    /// A launch that failed before any runtime existed is retried only within the window, then fails for good.
    pub(super) fn bounded_retry(
        &self,
        key: &SessionKey,
        error: HibernationError,
    ) -> HibernationError {
        let HibernationError::Pool(PoolError::Launch(reason)) = error else {
            return error;
        };
        let mut failing = self.failing_launches.lock();
        let since = *failing
            .entry(key.clone())
            .or_insert_with(tokio::time::Instant::now);
        if self.closed.load(Ordering::SeqCst) || since.elapsed() < self.launch_retry_window {
            return PoolError::Launch(reason).into();
        }
        failing.remove(key);
        PoolError::NeverRan(reason).into()
    }

    /// The one place every launch outcome passes: a failure is logged with who, what and why.
    pub(super) fn note_launch<T>(&self, key: &SessionKey, outcome: &Result<T, HibernationError>) {
        match outcome {
            Ok(_) => {
                self.failing_launches.lock().remove(key);
            }
            Err(error) => tracing::warn!(
                agent_id = %key.agent_id,
                harness = %key.harness_key,
                error = %redact_bearers(&error.to_string()),
                "agent runtime did not launch"
            ),
        }
    }

    /// Lets go of a warm session whose runtime is over, once its exit is proven, so the next turn launches afresh from
    /// the transcript; its native context may never have existed. Unproven, the session is held and says so.
    pub(crate) async fn release_ended(
        &self,
        key: &SessionKey,
        session_gen: i64,
        reason: &str,
    ) -> Result<(), HibernationError> {
        tracing::warn!(
            agent_id = %key.agent_id,
            harness = %key.harness_key,
            error = %redact_bearers(reason),
            "agent runtime ended before it took a message"
        );
        let adapter = self.adapter(key)?;
        let target = key.clone();
        let found = store::write(&self.daemon, move |tx| {
            Ok(store::load(tx.sql, &target)?
                .filter(|row| row.state == HandleState::Warm && row.session_gen == session_gen)
                .map(|row| (row, store::session_process(tx, &target))))
        })
        .await?;
        let Some((handle, process)) = found else {
            return Ok(());
        };
        let launch = store::launch_of(&handle, process.as_ref());
        let stopped = self
            .stop_runtime(adapter.as_ref(), &launch, process.as_ref())
            .await;
        if let Err(error) = &stopped {
            tracing::warn!(?key, %error, "could not prove an ended runtime gone; session held");
        }
        let (target, reason, gone) = (key.clone(), reason.to_owned(), stopped.is_ok());
        let fence = handle.fence();
        let observation_id = Self::observation_id(&handle);
        store::write(&self.daemon, move |tx| {
            if gone
                && !store::turn_open_on(tx, &target)?
                && store::settle_interrupted_effects(tx, &target, &observation_id)?.is_some()
            {
                store::release_warm(tx, &target, fence, true)?;
            } else {
                hold_and_report(tx, &target, fence, &reason)?;
            }
            Ok(())
        })
        .await?;
        self.transitioned(key);
        Ok(())
    }
}
