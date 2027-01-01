//! A session started under an older login, for an earlier pin, or in a folder that was replaced, takes no further turn: it is let go and relaunched once.

use rusqlite::types::Value;

use akort_daemon_authz::agent_tokens::bearers_outdated;

use super::*;
use crate::mission::checkout::session_is_stale;
use crate::routing::accounts::CredentialState;

/// Why a warm session may not take the next turn, and who else uses its host.
struct Outdated {
    why: String,
    source: Fence,
    neighbours: Vec<Neighbour>,
}

/// Another agent's session on the same host, which runs on that host's login until all of them have left it.
struct Neighbour {
    key: SessionKey,
    state: HandleState,
    busy: bool,
}

impl Outdated {
    /// Refuses before anything is stopped when a neighbour cannot leave the host now.
    fn neighbours_can_leave(&self) -> Result<(), DispatchError> {
        let held = self
            .neighbours
            .iter()
            .find(|other| other.state == HandleState::RecoveryHold);
        if let Some(held) = held {
            return Err(DispatchError::NotExecuted(format!(
                "this agent has to be restarted because {}, but agent {} is on hold on the same provider process; resume or stop that agent first",
                self.why, held.key.agent_id
            )));
        }
        match self.neighbours.iter().filter(|other| other.busy).count() {
            0 => Ok(()),
            busy => Err(DispatchError::Transient(format!(
                "this agent has to be restarted because {}; waiting for {busy} busy agent(s) on the same provider process",
                self.why
            ))),
        }
    }
}

fn unreadable(error: StoreError) -> DispatchError {
    DispatchError::Transient(format!("session login check failed: {error}"))
}

/// What is wrong with a session that recorded `launched`, now that its account has `current`.
fn older_login(
    account: &str,
    launched: Option<AccountStamp>,
    current: CredentialState,
) -> Option<String> {
    match launched {
        None => Some(format!(
            "its session does not record which login of account {account} it was started under"
        )),
        Some(stamp)
            if stamp.generation == current.generation
                && stamp.credential_epoch == current.epoch =>
        {
            None
        }
        Some(_) => Some(format!(
            "its session was started under an older login or key of account {account}"
        )),
    }
}

/// The login the process that will run a turn uses. A launch keeps its own for life, so it cannot go out of date between reading it and the gate, whose delivery fence checks that exact launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServingLogin {
    /// What the launch's record says; `None` for a launch without one.
    Recorded(Option<AccountStamp>),
    /// This daemon reads the key itself after the gate, for each turn: it is the gate's login or a newer one.
    ReadPerTurn,
    /// Another process runs the turn, and its adapter keeps no record of the login it was started under.
    Unrecorded,
}

impl ServingLogin {
    pub(crate) fn of(adapter: &dyn RuntimeAdapter, launch: &SessionLaunch) -> Self {
        match (adapter.records_launched_account(), adapter.runtime_class()) {
            (true, _) => Self::Recorded(adapter.launched_account(launch)),
            (false, RuntimeClass::InProcess) => Self::ReadPerTurn,
            (false, _) => Self::Unrecorded,
        }
    }

    /// The epoch a rejection of the turn is judged against, `None` when nothing proves one; `Err` says why the process may not run the turn now that `account` has `current`.
    pub(super) fn admitted_epoch(
        self,
        account: &str,
        current: Option<CredentialState>,
    ) -> Result<Option<u64>, String> {
        let Some(current) = current else {
            return Ok(None);
        };
        match self {
            Self::Recorded(launched) => match older_login(account, launched, current) {
                Some(why) => Err(why),
                None => Ok(Some(current.epoch)),
            },
            Self::ReadPerTurn => Ok(Some(current.epoch)),
            Self::Unrecorded => Ok(None),
        }
    }
}

/// Every other session on `handle`'s host. An adapter's URI names one host process, so equal URIs are the same host.
fn neighbours(tx: &Tx, handle: &SessionHandle) -> Result<Vec<Neighbour>, StoreError> {
    let Some(uri) = handle
        .control_channel_uri
        .as_deref()
        .filter(|uri| !uri.is_empty())
    else {
        return Ok(Vec::new());
    };
    let on_host = crate::session::query(
        tx.sql,
        "WHERE harness_key = ?1 AND control_channel_uri = ?2 AND state NOT IN ('hibernated', 'closed')",
        vec![
            Value::Text(handle.key.harness_key.clone()),
            Value::Text(uri.to_owned()),
        ],
    )?;
    on_host
        .into_iter()
        .filter(|other| other.key != handle.key)
        .map(|other| {
            let busy = other.state != HandleState::Warm || store::turn_open_on(tx, &other.key)?;
            Ok(Neighbour {
                key: other.key,
                state: other.state,
                busy,
            })
        })
        .collect()
}

const EARLIER_PIN: &str =
    "its session was started for an earlier account choice and can no longer call this daemon";

/// `None` for a session that may take a turn, and for one that is no longer warm at `session_gen`: the delivery fence refuses that one.
async fn inspect(
    daemon: &AkortDaemon,
    launcher: &Hibernator,
    adapter: &dyn RuntimeAdapter,
    key: &SessionKey,
    session_gen: i64,
) -> Result<Option<Outdated>, DispatchError> {
    let (target, records) = (key.clone(), adapter.records_launched_account());
    let mints = launcher.mints_bearer(adapter);
    let found = store::write(daemon, move |tx| {
        let warm = store::load(tx.sql, &target)?.filter(|handle| {
            handle.state == HandleState::Warm && handle.session_gen == session_gen
        });
        let Some(handle) = warm else {
            return Ok(None);
        };
        let current = match records {
            true => accounts::credential_state(tx.sql, &target.account_key)
                .map_err(|error| StoreError::Corrupt(error.to_string()))?,
            false => None,
        };
        let replaced = session_is_stale(tx.state(), &target, session_gen);
        let launch = store::launch_of(&handle, store::session_process(tx, &target).as_ref());
        let earlier_pin = mints
            && bearers_outdated(tx, &target.agent_id)
                .map_err(|error| StoreError::Corrupt(format!("agent bearers: {error:?}")))?;
        Ok(Some((handle, launch, current, replaced, earlier_pin)))
    })
    .await
    .map_err(unreadable)?;
    let Some((handle, launch, current, replaced, earlier_pin)) = found else {
        return Ok(None);
    };
    let why = match (replaced, current) {
        (true, _) => Some("its working folder was replaced".to_owned()),
        (false, Some(current)) => {
            older_login(&key.account_key, adapter.launched_account(&launch), current)
        }
        (false, None) => None,
    };
    let source = handle.fence();
    let (why, neighbours) = match why {
        Some(why) => {
            let found = store::write(daemon, move |tx| neighbours(tx, &handle)).await;
            (why, found.map_err(unreadable)?)
        }
        // A bearer belongs to one session, so nobody else has to leave the host.
        None if earlier_pin => (EARLIER_PIN.to_owned(), Vec::new()),
        None => return Ok(None),
    };
    Ok(Some(Outdated {
        why,
        source,
        neighbours,
    }))
}

/// The outdated session, once every neighbour has left its host; `None` when the session may take the turn.
async fn cleared(
    daemon: &AkortDaemon,
    launcher: &Hibernator,
    adapter: &dyn RuntimeAdapter,
    key: &SessionKey,
    session_gen: i64,
) -> Result<Option<Outdated>, DispatchError> {
    let Some(outdated) = inspect(daemon, launcher, adapter, key, session_gen).await? else {
        return Ok(None);
    };
    outdated.neighbours_can_leave()?;
    for other in &outdated.neighbours {
        // Its own fences decide: a neighbour that got work since then keeps its session.
        launcher.hibernate(&other.key).await.map_err(|error| {
            DispatchError::Transient(format!(
                "this agent has to be restarted because {}; agent {} on the same provider process could not be paused: {error}",
                outdated.why, other.key.agent_id
            ))
        })?;
    }
    Ok(Some(outdated))
}

/// The one relaunch must have reached the current login; a second one would loop.
async fn relaunched_current(
    daemon: &AkortDaemon,
    launcher: &Hibernator,
    adapter: &dyn RuntimeAdapter,
    key: &SessionKey,
    session_gen: i64,
) -> Result<i64, DispatchError> {
    let Some(still) = inspect(daemon, launcher, adapter, key, session_gen).await? else {
        return Ok(session_gen);
    };
    still.neighbours_can_leave()?;
    tracing::warn!(
        code = "outdated_after_relaunch",
        agent_id = %key.agent_id,
        account_id = %key.account_key,
        session_gen,
        reason = %still.why,
        "a relaunched session is still outdated; the message is refused"
    );
    Err(DispatchError::NotExecuted(format!(
        "the agent was restarted, but {}; stop the agents on this account and send the message again",
        still.why
    )))
}

impl PoolRunner {
    /// The session that takes this Send, on its account's current login and in its current folder, and whether it was warm already.
    pub(super) async fn prepare_session_for_delivery(
        &self,
        key: &SessionKey,
        authorized: bool,
        auth: &DispatchAuthorization,
        claim: &OutboxClaim,
        origin: TurnFence,
    ) -> Result<(i64, bool), DispatchError> {
        let (session_gen, reused) = self
            .session_for_delivery(key, authorized, auth, claim, origin)
            .await?;
        let Some(adapter) = self.adapter(key) else {
            return Err(DispatchError::NotExecuted(format!(
                "no runtime adapter for harness {}",
                key.harness_key
            )));
        };
        let (daemon, adapter) = (&self.daemon, adapter.as_ref());
        let Some(outdated) = cleared(daemon, &self.launcher, adapter, key, session_gen).await?
        else {
            return Ok((session_gen, reused));
        };
        self.launcher
            .release_outdated(key, session_gen, auth, claim, &outdated.why)
            .await
            .map_err(|error| {
                DispatchError::Transient(format!("outdated session not released: {error}"))
            })?
            .map_err(block_error)?;
        let relaunched = launched(self.launcher.wake(key).await)?;
        relaunched_current(daemon, &self.launcher, adapter, key, relaunched)
            .await
            .map(|session_gen| (session_gen, false))
    }
}

/// The session a restart may seed. An outdated one is retired again without a replay, because the seed carries the context.
pub(crate) async fn seedable(
    restarter: &Restarter<'_>,
    key: &SessionKey,
    claim: &OutboxClaim,
    envelopes: &RestartEnvelopes,
    session_gen: i64,
) -> Result<i64, DispatchError> {
    // `seed` refuses a missing adapter with its own reason.
    let Some(adapter) = (restarter.adapter)(key) else {
        return Ok(session_gen);
    };
    let (daemon, launcher, adapter) = (restarter.daemon, restarter.launcher, adapter.as_ref());
    if envelopes.rotation.is_some() {
        // A rotation names the one generation it may seed, and another relaunch would pass it.
        return match inspect(daemon, launcher, adapter, key, session_gen).await? {
            None => Ok(session_gen),
            Some(outdated) => Err(DispatchError::NotExecuted(format!(
                "the rotation cannot continue because {}; restart the agent",
                outdated.why
            ))),
        };
    }
    let Some(outdated) = cleared(daemon, launcher, adapter, key, session_gen).await? else {
        return Ok(session_gen);
    };
    tracing::info!(
        code = "outdated_restart_target_retired",
        agent_id = %key.agent_id,
        account_id = %key.account_key,
        session_gen,
        reason = %outdated.why,
        "relaunching a restarted agent before its seed"
    );
    restarter
        .retire(key, claim, outdated.source, envelopes.origin)
        .await?;
    let relaunched = launched(
        launcher
            .relaunch_retired(key, claim, envelopes.origin)
            .await,
    )?;
    relaunched_current(daemon, launcher, adapter, key, relaunched).await
}
