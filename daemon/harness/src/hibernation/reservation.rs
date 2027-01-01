//! Reserving a turn's delivery, as one step a larger transaction can contain.

use std::sync::atomic::Ordering;

use super::Hibernator;
use crate::mission::RestartProgress;
use crate::pool::{RuntimeClass, SessionKey, SessionLaunch};
use crate::session_store::{self as store, DispatchBlock, StoreError};
use crate::state::ActiveAttempt;
use crate::storage::Tx;

/// Everything [`Hibernator::reserve_delivery`] writes, read outside the writer.
pub(crate) struct Reservation {
    auth: store::DispatchAuthorization,
    key: SessionKey,
    session_gen: i64,
    launch: SessionLaunch,
    claim: store::OutboxClaim,
    attempt: ActiveAttempt,
    progress: Option<RestartProgress>,
    instance: String,
    in_process: bool,
    self_flock_binding: Option<String>,
}

impl Reservation {
    pub(crate) fn auth(&self) -> &store::DispatchAuthorization {
        &self.auth
    }

    pub(crate) fn claim(&self) -> &store::OutboxClaim {
        &self.claim
    }

    /// Revalidation, claim, `Reserved` attempt and optional progress; the caller rolls an `Err` back.
    pub(crate) fn commit(&self, tx: &mut Tx) -> Result<Result<(), DispatchBlock>, StoreError> {
        let outcome = store::reserve_delivery(
            tx,
            &self.auth,
            &self.key,
            self.session_gen,
            &self.launch,
            &self.claim,
            self.attempt.clone(),
            self.progress.as_ref(),
        )?;
        if outcome.is_ok() {
            store::record_attempt_daemon(
                tx,
                &self.key.agent_id,
                &self.attempt,
                &self.instance,
                self.in_process,
            );
            if let Some(bound) = &self.self_flock_binding
                && let Err(error) = store::record_self_process_handoff(tx, &self.instance, bound)
            {
                tracing::warn!(agent_id = %self.key.agent_id, %error, "the daemon's own process is not recorded beside a reservation");
            }
        }
        Ok(outcome)
    }
}

impl Hibernator {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn reservation(
        &self,
        auth: &store::DispatchAuthorization,
        key: &SessionKey,
        session_gen: i64,
        launch: &SessionLaunch,
        claim: &store::OutboxClaim,
        attempt: ActiveAttempt,
        progress: Option<RestartProgress>,
    ) -> Result<Reservation, DispatchBlock> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(DispatchBlock::ShuttingDown);
        }
        let instance = self.instance().to_owned();
        let in_process = self
            .adapters
            .get(&key.harness_key)
            .is_some_and(|adapter| adapter.runtime_class() == RuntimeClass::InProcess);
        let self_flock_binding = (in_process
            && crate::daemon::DaemonInstance::is_legacy_uuid(&instance))
        .then(|| self.ensure_self_flock_binding())
        .flatten();
        Ok(Reservation {
            auth: auth.clone(),
            key: key.clone(),
            session_gen,
            launch: launch.clone(),
            claim: claim.clone(),
            attempt,
            progress,
            instance,
            in_process,
            self_flock_binding,
        })
    }

    /// A [`Reservation`] in a transaction of its own; any refusal rolls all of it back.
    #[allow(clippy::too_many_arguments)]
    pub async fn reserve_delivery(
        &self,
        auth: &store::DispatchAuthorization,
        key: &SessionKey,
        session_gen: i64,
        launch: &SessionLaunch,
        claim: &store::OutboxClaim,
        attempt: ActiveAttempt,
        progress: Option<RestartProgress>,
    ) -> Result<(), DispatchBlock> {
        let reservation =
            self.reservation(auth, key, session_gen, launch, claim, attempt, progress)?;
        store::write(&self.daemon, move |tx| reservation.commit(tx))
            .await
            .map_err(|error| match error {
                StoreError::Blocked(block) => block,
                error => DispatchBlock::ResumeFailed {
                    reason: error.to_string(),
                },
            })?
    }
}
