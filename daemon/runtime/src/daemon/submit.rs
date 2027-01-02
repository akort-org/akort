use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_daemon_authz::authz::{self, ActorKind};
use akort_proto::v1;
use tonic::Status;

use super::{
    AGENT_NOT_ADMITTING, Actor, Admission, AkortDaemon, AuthorizeCheck, Command, CommandIdentity,
    DRAINING_FOR_UPDATE, PeerTransport, admitted_while_draining,
};
use crate::error::DaemonError;
use crate::mesh;
use crate::storage::{self, CommandEnvelope};

impl AkortDaemon {
    pub async fn submit<C: Command>(
        &self,
        actor: &Actor,
        request: C,
    ) -> Result<v1::Receipt, Status> {
        let local = mesh::ConnCtx::from_peer_transport(PeerTransport::InProcess);
        self.submit_from(actor, &local, request).await
    }

    /// `ctx` carries the verified connection identity (S1) that peer admission re-checks in the writer.
    pub async fn submit_from<C: Command>(
        &self,
        actor: &Actor,
        ctx: &mesh::ConnCtx,
        request: C,
    ) -> Result<v1::Receipt, Status> {
        self.submit_then(actor, ctx, request, || Ok(())).await
    }

    /// Runs `after_commit` on the writer right after the command settles, even if this future is dropped once queued.
    pub(super) async fn submit_then<C: Command>(
        &self,
        actor: &Actor,
        ctx: &mesh::ConnCtx,
        request: C,
        after_commit: impl FnOnce() -> Result<(), DaemonError> + Send + 'static,
    ) -> Result<v1::Receipt, Status> {
        if actor.device.is_empty() {
            return Err(Status::unauthenticated(
                "authenticated device_id is required",
            ));
        }
        if C::PEER_ONLY {
            self.mesh().require_peer_daemons()?;
        }
        if self.is_draining_for_update() && !admitted_while_draining(C::METHOD, actor) {
            return Err(Status::unavailable(DRAINING_FOR_UPDATE));
        }
        self.verify_actor_active(actor).await?;
        let identity = request.identity(&self.store.env)?;
        if identity
            .device
            .as_deref()
            .is_some_and(|device| device != actor.device)
        {
            return Err(Status::permission_denied(
                "meta.device_id does not match the authenticated device",
            ));
        }
        let peer_command = mesh::policy::PeerCommand::extract(actor, ctx, &request);
        let authorize = self.command_guard(actor, peer_command.clone(), &request, &identity);
        let drain_admitted = admitted_while_draining(C::METHOD, actor);
        let draining = self.draining_for_update.clone();
        let envelope = CommandEnvelope {
            method: C::METHOD,
            actor: actor.principal.clone(),
            sender: actor.kind.clone(),
            device: actor.device.clone(),
            request_id: identity.request_id,
            target: Some(identity.target),
            request: request.idempotency_bytes(),
            redacted_request: request.ledger_bytes(),
        };
        let admission = self
            .admit_authorized(&request, actor, authorize.clone())
            .await?;
        let guard: storage::PreReplayGuard = Box::new(move |sql, state| authorize(sql, state));
        let settled = request.settled_hook(self, actor);
        #[cfg(test)]
        if let Some(probe) = self.enqueue_probe.lock().take() {
            let _ = probe.send(());
        }
        let (result, after) = self
            .store
            .run(move |writer| {
                let commit_fence = admission.as_ref().and_then(commit_fence);
                let result = writer.command_checked(
                    &envelope,
                    Some(guard),
                    |sql, state| {
                        // Re-checked under the writer: a command admitted before the drain began must not commit after it.
                        if !drain_admitted && draining.load(Ordering::Acquire) {
                            return Err(Status::unavailable(DRAINING_FOR_UPDATE));
                        }
                        request.validate()?;
                        mesh::policy::fresh_peer(sql, state, peer_command.as_ref())
                    },
                    |tx| C::decide_admitted(tx, &request, admission),
                );
                drop(commit_fence);
                if let (Some(settled), Ok(Ok(receipt))) = (settled, &result) {
                    settled(receipt);
                }
                (result, after_commit())
            })
            .await?;
        after?;
        result?
    }

    /// What the writer checks before it runs or replays `request`, for every transaction written on its behalf.
    pub(crate) fn command_guard<C: Command>(
        &self,
        actor: &Actor,
        peer_command: Option<mesh::policy::PeerCommand>,
        request: &C,
        identity: &CommandIdentity,
    ) -> Arc<AuthorizeCheck> {
        let action = request.auth_action(identity);
        let replay_request_id = identity.request_id.clone();
        let replay_request_bytes = request.idempotency_bytes();
        let actor_for_guard = actor.clone();
        let target_for_guard = identity.target.clone();
        let clock = self.clock.clone();
        Arc::new(move |sql, state| {
            if mesh::policy::pre_replay(sql, &actor_for_guard, peer_command.as_ref())?
                == mesh::policy::PreReplay::Settled
            {
                return Ok(());
            }
            authz::verify_actor_active_in_tx_at(
                sql,
                state,
                &actor_for_guard,
                clock.now().timestamp_millis(),
            )?;
            authz::authorize_command_with_replay(
                Some(sql),
                state,
                &actor_for_guard,
                &action,
                &target_for_guard,
                Some(authz::ReplayContext {
                    method: C::METHOD,
                    client_request_id: &replay_request_id,
                    request_bytes: &replay_request_bytes,
                }),
            )?;
            // Runs inside the writer's IMMEDIATE tx before replay: retryable, never recorded.
            if let ActorKind::Agent { agent_id, .. } = &actor_for_guard.kind
                && akort_daemon_mission::harness::session_store::admission_for(sql, agent_id)
                    != akort_daemon_mission::harness::session_store::Admission::Admit
            {
                return Err(Status::unavailable(AGENT_NOT_ADMITTING));
            }
            Ok(())
        })
    }

    /// Runs `request`'s admission IO only once `authorize` passes on the ledger reader; the writer re-runs it.
    pub(crate) async fn admit_authorized<C: Command>(
        &self,
        request: &C,
        actor: &Actor,
        authorize: Arc<AuthorizeCheck>,
    ) -> Result<Option<Admission>, Status> {
        let Some(admit) = request.admit(self, actor) else {
            return Ok(None);
        };
        let state = self.store.state.clone();
        self.store
            .read_sql(move |sql| Ok(authorize(sql, &state.read())))
            .await??;
        Ok(Some(admit.await))
    }
}

/// What an admission holds strictly past the COMMIT of its command.
fn commit_fence(admission: &Admission) -> Option<Arc<dyn Send + Sync>> {
    let commit = admission.downcast_ref::<crate::bound::import::AdmittedCommit>()?;
    Some(commit.turn())
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::task::{Context, Waker};

    use super::super::RequestKey;
    use super::super::test_support::{TempDir, live_target, open_seeded};
    use super::*;

    #[tokio::test]
    async fn an_import_commit_still_holds_its_turn_past_commit() {
        let dir = TempDir::new("import-turn-past-commit");
        let daemon = open_seeded(&dir);
        let actor = Actor::owner();
        let request = v1::CommitImportRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                target: Some(live_target()),
                expected_revision: 0,
                device_id: actor.device.clone(),
            }),
            manifest_ref: None,
        };
        let key = RequestKey {
            principal: actor.principal.clone(),
            device: actor.device.clone(),
            request_id: request
                .meta
                .as_ref()
                .expect("meta")
                .client_request_id
                .clone(),
        };
        let admission: Admission =
            Box::new(crate::bound::import::admit_commit(&daemon, &actor, &request).await);
        let held = commit_fence(&admission).expect("an import holds its turn");
        let mut next = Box::pin(daemon.import_turns.take(key));
        let mut cx = Context::from_waker(Waker::noop());

        // The decision consumes the admission inside the transaction, before COMMIT.
        drop(admission);
        assert!(next.as_mut().poll(&mut cx).is_pending());
        drop(held);
        assert!(next.as_mut().poll(&mut cx).is_ready());
        daemon.shutdown();
    }
}
