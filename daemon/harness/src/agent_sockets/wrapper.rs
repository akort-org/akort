//! The adapter in front of every provider adapter: it readies the agent's sockets and account access for each launch.

use std::collections::BTreeSet;
use std::sync::Arc;

use super::{AgentSockets, Wanted, permits};
use crate::Io;
use crate::pool::{
    AccountStamp, CancelOutcome, LaunchContract, LaunchSpec, PoolError, Prepared, ProbeOutcome,
    ProbeTarget, ReattachRefused, Reattached, RuntimeAdapter, RuntimeClass, SessionBinding,
    SessionKey, SessionLaunch, TerminateOutcome, TurnAccepted, TurnAttempt, TurnReconcile,
    TurnRequest,
};

/// The adapter whose agents run without a sandbox.
const ANTIGRAVITY: &str = "antigravity";

/// Every step of a launch finds the agent's sockets ready and sees the same endpoint, proxy access and account numbers.
pub struct WithAgentSockets {
    pub(super) inner: Arc<dyn RuntimeAdapter>,
    pub(super) sockets: Arc<AgentSockets>,
    /// Bind tokens of sessions reattached without their proxy; they name no account numbers, so the gate relaunches them.
    cut_off: parking_lot::Mutex<BTreeSet<String>>,
}

impl WithAgentSockets {
    pub fn new(inner: Arc<dyn RuntimeAdapter>, sockets: Arc<AgentSockets>) -> Self {
        Self {
            inner,
            sockets,
            cut_off: parking_lot::Mutex::default(),
        }
    }

    /// Called with the result of a start, so an attempt that falls back from resume to spawn is logged once.
    fn note_full_access(&self, key: &SessionKey, started: &Result<SessionLaunch, PoolError>) {
        if permits::may_run(started)
            && self.inner.adapter_key() == ANTIGRAVITY
            && self.sockets.full_access(&key.agent_id)
        {
            tracing::warn!(
                code = "antigravity_unsandboxed_full_access",
                agent_id = %key.agent_id,
                account_id = %key.account_key,
                "this Antigravity agent runs without a sandbox and acts without asking"
            );
        }
    }
}

impl RuntimeAdapter for WithAgentSockets {
    fn adapter_key(&self) -> &'static str {
        self.inner.adapter_key()
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.inner.runtime_class()
    }

    fn seals_agent_bearer(&self) -> bool {
        self.inner.seals_agent_bearer()
    }

    fn launch_contract(&self) -> LaunchContract {
        self.inner.launch_contract()
    }

    fn reconnectable(&self) -> bool {
        self.inner.reconnectable()
    }

    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            let spec = self.sockets.launch_spec(key, spec, true).await?;
            self.permitted(key, || self.inner.prepare(key, &spec)).await
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            let spec = self.sockets.launch_spec(key, spec, false).await?;
            let started = self
                .permitted(key, || self.inner.spawn(key, &spec, binding))
                .await;
            self.note_full_access(key, &started);
            started
        })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            let spec = self.sockets.launch_spec(key, spec, false).await?;
            let started = self
                .permitted(key, || {
                    self.inner.resume(key, &spec, external_session_id, binding)
                })
                .await;
            self.note_full_access(key, &started);
            started
        })
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async move {
            let resolved = self.sockets.upstreams.resolve(&key.account_key).await;
            let upstream = match &resolved {
                Ok(grant) => grant.as_ref().and_then(|grant| grant.loopback),
                Err(_) => None,
            };
            let wanted = Wanted {
                upstream,
                replace: false,
            };
            // Rebind agent sockets before reattaching; map failures to Mismatch, never Absent.
            let follows = match self.sockets.serve(&key.agent_id, wanted).await {
                Ok(follows) => follows,
                Err(error) => {
                    tracing::warn!(
                        agent_id = %key.agent_id,
                        %error,
                        "failed to rebind agent sockets before reattach"
                    );
                    return Err(ReattachRefused::Mismatch);
                }
            };
            let cut_off = match resolved {
                Err(reason) => Some(reason),
                Ok(_) if !follows => Some("a newer launch uses the agent's network".to_owned()),
                Ok(_) => None,
            };
            let reattached = self.inner.reattach(key, binding).await;
            if matches!(reattached, Err(ReattachRefused::Absent)) {
                self.sockets.something_ended();
            }
            let reattached = reattached?;
            // Still reattached, or its running turn could be neither followed nor stopped.
            let token = &reattached.launch.session_bind_token;
            if let Some(reason) = cut_off {
                tracing::warn!(
                    code = "reattached_without_proxy",
                    agent_id = %key.agent_id,
                    account_id = %key.account_key,
                    %reason,
                    "a running session may not reach its account's proxy; it is relaunched before its next turn"
                );
                self.cut_off.lock().insert(token.clone());
            } else {
                self.cut_off.lock().remove(token);
            }
            Ok(reattached)
        })
    }

    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let ended = self.inner.terminate(launch).await;
            // Also after an error, which may have ended a part of it.
            self.sockets.something_ended();
            let ended = ended?;
            self.cut_off.lock().remove(&launch.session_bind_token);
            Ok(ended)
        })
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        self.inner.deliver_turn(launch, turn)
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        self.inner.reconcile_turn(launch, intent_key)
    }

    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        self.inner.cancel_turn(launch, attempt)
    }

    fn steer_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        text: &'a str,
    ) -> Io<'a, Result<(), PoolError>> {
        self.inner.steer_turn(launch, attempt, text)
    }

    fn attachments_readable(&self, launch: &SessionLaunch) -> Result<(), String> {
        self.inner.attachments_readable(launch)
    }

    fn launched_account(&self, launch: &SessionLaunch) -> Option<AccountStamp> {
        if self.cut_off.lock().contains(&launch.session_bind_token) {
            return None;
        }
        self.inner.launched_account(launch)
    }

    fn replays_turn_output(&self) -> bool {
        self.inner.replays_turn_output()
    }

    fn records_launched_account(&self) -> bool {
        self.inner.records_launched_account()
    }

    fn probe<'a>(&'a self, target: &'a ProbeTarget) -> Io<'a, ProbeOutcome> {
        self.inner.probe(target)
    }

    fn turn_identity<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        self.inner.turn_identity(launch, attempt)
    }

    fn resume_tracking<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        self.inner
            .resume_tracking(launch, attempt, provider_turn_id)
    }

    fn cancel_provider_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        self.inner
            .cancel_provider_turn(launch, attempt, provider_turn_id)
    }
}
