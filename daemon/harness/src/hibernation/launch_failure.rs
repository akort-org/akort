//! What a failed launch or a dead runtime means for its session: said in the log and the thread, and never retried in silence.

use std::sync::atomic::Ordering;
use std::time::Duration;

use akort_proto::v1;

use super::{HibernationError, Hibernator, failed_unstarted, proves_not_started};
use crate::containment::ScopeJoin;
use crate::pool::{NotRun, PoolError, RuntimeAdapter, SessionKey};
use crate::session_store::{self as store, DispatchBlock, HandleState, SessionHandle, StoreError};
use crate::storage::Tx;

/// How long one session's launches may keep failing before a runtime exists; then the message that asked for it fails.
pub const LAUNCH_RETRY_WINDOW: Duration = Duration::from_secs(10);

/// Settles what a failed launch proves: `true` with an error that says so, or `false` with one that never claims it.
pub(super) fn classify(join: Option<&ScopeJoin>, error: PoolError) -> (bool, PoolError) {
    let unstarted = failed_unstarted(join, &error);
    let error = match error {
        PoolError::NeverRan(reason) if !unstarted => PoolError::Launch(reason.to_string()),
        error if unstarted && !proves_not_started(&error) => {
            PoolError::LaunchRefused(error.to_string())
        }
        error => error,
    };
    (unstarted, error)
}

/// `error` in the words the log and the thread may quote.
pub(super) fn shown(key: &SessionKey, error: &HibernationError) -> String {
    match error {
        HibernationError::Pool(error) => error.shown(&key.harness_key),
        error => error.to_string(),
    }
}

/// Holds `key` with the process `error` names, if any, and says so in its thread, in the tx that takes the hold.
pub(super) fn hold_and_report(
    tx: &mut Tx,
    key: &SessionKey,
    fence: store::Fence,
    error: &PoolError,
) -> Result<store::SessionHandle, StoreError> {
    let stray = match error {
        PoolError::MayStillRun(stray) => stray.as_ref(),
        _ => None,
    };
    let held = store::hold_failed_launch(tx, key, fence, stray)?;
    report_hold(tx, key, &error.shown(&key.harness_key))?;
    Ok(held)
}

pub(super) fn report_hold(tx: &mut Tx, key: &SessionKey, reason: &str) -> Result<(), StoreError> {
    crate::mission::delivery::mark_held(tx, &key.agent_id, reason)
        .map_err(|rejection| StoreError::Effect(format!("held marker: {rejection:?}")))
}

type Releasable = (SessionHandle, Option<v1::OwnedProcess>);

/// The warm session `auth` and `claim` may still replace, or why not.
fn releasable(
    tx: &Tx,
    key: &SessionKey,
    session_gen: i64,
    auth: &store::DispatchAuthorization,
    claim: &store::OutboxClaim,
) -> Result<Result<Releasable, DispatchBlock>, StoreError> {
    let Some(handle) = store::load(tx.sql, key)? else {
        return Ok(Err(DispatchBlock::FenceMoved));
    };
    let process = store::session_process(tx, key);
    let launch = store::launch_of(&handle, process.as_ref());
    if let Err(block) = store::revalidate_delivery(tx, auth, key, session_gen, &launch) {
        return Ok(Err(block));
    }
    if store::agent_has_recovery_hold(tx, &key.agent_id)? {
        return Ok(Err(DispatchBlock::RecoveryHold));
    }
    let claimed = store::restart_row(tx, &claim.intent_key)?.is_some_and(|row| {
        row.state == "claimed" && row.claim_generation == claim.claim_generation
    });
    // Effects that another session of the agent may own cannot be settled here, and would turn the release into a hold.
    let settleable = store::attributable_claims(tx, key)?.is_some();
    if !claimed || !settleable || store::turn_open_on(tx, key)? {
        return Ok(Err(DispatchBlock::FenceMoved));
    }
    Ok(Ok((handle, process)))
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
        PoolError::NeverRan(NotRun::KeptFailing(key.harness_key.clone())).into()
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
                error = %shown(key, error),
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
        why: NotRun,
    ) -> Result<(), HibernationError> {
        tracing::warn!(
            agent_id = %key.agent_id,
            harness = %key.harness_key,
            error = %why,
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
        let reason = PoolError::NeverRan(why).shown(&key.harness_key);
        self.let_go(adapter.as_ref(), &handle, process.as_ref(), reason)
            .await
            .map(drop)
    }

    /// Whether a launch on `adapter` gets a bearer of its own, bound to the pin it is launched for.
    pub(crate) fn mints_bearer(&self, adapter: &dyn RuntimeAdapter) -> bool {
        self.token_authority.is_some() && adapter.seals_agent_bearer()
    }

    /// Lets go of a warm session whose login, folder or pin was replaced, so that its next launch replays the thread.
    /// The Send's fences are read before anything stops: a Stop, pin or claim that moved leaves the session alone.
    pub(crate) async fn release_outdated(
        &self,
        key: &SessionKey,
        session_gen: i64,
        auth: &store::DispatchAuthorization,
        claim: &store::OutboxClaim,
        why: &str,
    ) -> Result<Result<(), DispatchBlock>, HibernationError> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(Err(DispatchBlock::ShuttingDown));
        }
        let adapter = self.adapter(key)?;
        let (target, auth, claim) = (key.clone(), auth.clone(), claim.clone());
        let found = store::write(&self.daemon, move |tx| {
            releasable(tx, &target, session_gen, &auth, &claim)
        })
        .await?;
        let (handle, process) = match found {
            Ok(found) => found,
            Err(block) => return Ok(Err(block)),
        };
        tracing::info!(
            code = "outdated_session_released",
            agent_id = %key.agent_id,
            account_id = %key.account_key,
            session_gen,
            reason = %why,
            "relaunching an agent on its current login, folder and pin"
        );
        let reason = format!(
            "this agent has to be restarted because {why}, but its old process could not be proven stopped"
        );
        let released = self
            .let_go(adapter.as_ref(), &handle, process.as_ref(), reason)
            .await?;
        Ok(match released {
            true => Ok(()),
            false => Err(DispatchBlock::RecoveryHold),
        })
    }

    /// Stops `handle`'s runtime and hibernates it for a transcript replay; `false`: its exit is unproven and it is held for `held_reason`.
    async fn let_go(
        &self,
        adapter: &dyn RuntimeAdapter,
        handle: &SessionHandle,
        process: Option<&v1::OwnedProcess>,
        held_reason: String,
    ) -> Result<bool, HibernationError> {
        let key = &handle.key;
        let launch = store::launch_of(handle, process);
        let stopped = self.stop_runtime(adapter, &launch, process).await;
        if let Err(error) = &stopped {
            tracing::warn!(?key, %error, "could not prove a runtime gone; session held");
        }
        let (target, gone) = (key.clone(), stopped.is_ok());
        let fence = handle.fence();
        let observation_id = Self::observation_id(handle);
        let released = store::write(&self.daemon, move |tx| {
            let released = gone
                && !store::turn_open_on(tx, &target)?
                && store::settle_interrupted_effects(tx, &target, &observation_id)?.is_some();
            if released {
                store::release_warm(tx, &target, fence, true)?;
            } else {
                store::hold_failed_launch(tx, &target, fence, None)?;
                report_hold(tx, &target, &held_reason)?;
            }
            Ok(released)
        })
        .await?;
        self.transitioned(key);
        Ok(released)
    }
}
