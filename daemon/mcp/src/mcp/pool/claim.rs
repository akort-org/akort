use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_daemon_authz::authz::ActorKind;
use akort_proto::v1;
use serde_json::Value;
use tokio::sync::Notify;

use super::effects::{
    ExternalEffectClaim, claim_external_tool_effect, settle_external_tool_effect,
};
use super::entry::PooledWorkerEntry;
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::PreparedSpill;
use crate::mcp_config::ExternalMcpServerSpec;

/// Callers hold the workers lock, so no admission can slip between removal and the draining mark.
pub(super) fn mark_draining(entries: &[Arc<PooledWorkerEntry>]) {
    for entry in entries {
        entry.draining.store(true, Ordering::Release);
    }
}

#[derive(Default)]
pub(super) struct ClaimSettlers {
    outstanding: AtomicUsize,
    idle_notify: Notify,
}

struct SettlerSlot(Arc<ClaimSettlers>);

impl Drop for SettlerSlot {
    fn drop(&mut self) {
        if self.0.outstanding.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.idle_notify.notify_waiters();
        }
    }
}

impl ClaimSettlers {
    /// Runs claim/settle work on the runtime so a dropped caller cannot cancel it midway.
    fn spawn<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Option<tokio::task::JoinHandle<T>> {
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        self.outstanding.fetch_add(1, Ordering::AcqRel);
        let slot = SettlerSlot(self.clone());
        Some(runtime.spawn(async move {
            let _slot = slot;
            work.await
        }))
    }

    pub(super) async fn idle(&self, deadline: tokio::time::Instant) -> bool {
        loop {
            let notified = self.idle_notify.notified();
            if self.outstanding.load(Ordering::Acquire) == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.outstanding.load(Ordering::Acquire) == 0;
            }
        }
    }
}

type CallPayload = (Value, Option<crate::mcp::tools::JsonRef>);

#[derive(Debug, PartialEq)]
pub(super) enum SettleVerdict {
    Written(Option<CallPayload>),
    Released,
    Refused(v1::IssueCode),
    AlreadySettled,
}

pub(super) enum ClaimOutcome {
    Completed {
        is_error: bool,
        spill: Box<PreparedSpill>,
    },
    Failed(String),
    Release(&'static str),
}

/// An admitted external-tool claim: settles at most once and releases itself if dropped unsettled.
pub(super) struct ClaimLease {
    daemon: Arc<AkortDaemon>,
    settlers: Arc<ClaimSettlers>,
    actor: Actor,
    tool_key: String,
    pub(super) claim: Option<ExternalEffectClaim>,
}

impl ClaimLease {
    pub(super) async fn claim(
        daemon: &Arc<AkortDaemon>,
        settlers: &Arc<ClaimSettlers>,
        actor: &Actor,
        spec: &ExternalMcpServerSpec,
        tool_key: &str,
        call_id: &str,
        mcp_session_id: Option<&str>,
    ) -> Result<Option<Self>, McpError> {
        if !matches!(actor.kind, ActorKind::Agent { .. }) {
            return Ok(None);
        }
        let (lease_tx, lease_rx) = tokio::sync::oneshot::channel();
        let (daemon, task_settlers) = (daemon.clone(), settlers.clone());
        let (actor, tool_key, call_id) = (actor.clone(), tool_key.to_owned(), call_id.to_owned());
        let spec = spec.clone();
        let mcp_session_id = mcp_session_id.map(str::to_owned);
        settlers
            .spawn(async move {
                let leased =
                    claim_external_tool_effect(&daemon, &actor, &spec, &call_id, mcp_session_id)
                        .await
                        .map(|claim| Self {
                            daemon,
                            settlers: task_settlers,
                            actor,
                            tool_key,
                            claim: Some(claim),
                        });
                // An unsent lease (caller gone) drops here, which releases its claim.
                let _ = lease_tx.send(leased);
            })
            .ok_or_else(|| McpError::Internal("no runtime to supervise the tool claim".into()))?;
        lease_rx
            .await
            .map_err(|_| McpError::Internal("tool claim task ended without a result".into()))?
            .map(Some)
    }

    pub(super) async fn settle(
        mut self,
        outcome: ClaimOutcome,
    ) -> Result<Option<CallPayload>, McpError> {
        let settler = self
            .dispatch(outcome)
            .ok_or_else(|| McpError::Internal("no runtime to settle the tool claim".into()))?;
        let verdict = settler
            .await
            .map_err(|err| McpError::Internal(format!("tool claim settler failed: {err}")))??;
        match verdict {
            SettleVerdict::Refused(code) => Err(McpError::from_issue_code(
                code,
                "external tool result discarded at settle",
            )),
            SettleVerdict::Written(payload) => Ok(payload),
            SettleVerdict::Released | SettleVerdict::AlreadySettled => Ok(None),
        }
    }

    fn dispatch(
        &mut self,
        outcome: ClaimOutcome,
    ) -> Option<tokio::task::JoinHandle<Result<SettleVerdict, McpError>>> {
        let claim = self.claim.take()?;
        let daemon = self.daemon.clone();
        let actor = self.actor.clone();
        let tool_key = self.tool_key.clone();
        self.settlers.spawn(async move {
            let fallback = claim.clone();
            let settled = settle_external_tool_effect(
                &daemon,
                actor.clone(),
                claim,
                tool_key.clone(),
                outcome,
            )
            .await;
            if let Err(err) = &settled {
                // The settle tx rolled back (spill included); record the failure so the claim is not stranded.
                let failed = ClaimOutcome::Failed(format!("err:settle_failed:{}", err.code()));
                let _ =
                    settle_external_tool_effect(&daemon, actor, fallback, tool_key, failed).await;
            }
            settled
        })
    }
}

impl Drop for ClaimLease {
    fn drop(&mut self) {
        if self.claim.is_some() && self.dispatch(ClaimOutcome::Release("cancelled")).is_none() {
            tracing::warn!("external tool claim dropped outside a runtime; it stays claimed");
        }
    }
}

/// Settles a completed RPC; with a claim, the spill commits in the fenced settle tx, and a spill failure settles it failed.
pub(super) async fn settle_call_outcome(
    daemon: &AkortDaemon,
    lease: Option<ClaimLease>,
    is_error: bool,
    prepared: Result<PreparedSpill, McpError>,
) -> Result<CallPayload, McpError> {
    let spill = match prepared {
        Ok(spill) => spill,
        Err(err) => {
            if let Some(lease) = lease {
                let failed = format!("err:spill_failed:{}", err.code());
                let _ = lease.settle(ClaimOutcome::Failed(failed)).await;
            }
            return Err(err);
        }
    };
    match (lease, spill) {
        (Some(lease), spill) => lease
            .settle(ClaimOutcome::Completed {
                is_error,
                spill: Box::new(spill),
            })
            .await?
            .ok_or_else(|| McpError::Internal("external tool claim was already settled".into())),
        (None, PreparedSpill::Inline(payload)) => Ok((payload, None)),
        (None, spill) => daemon
            .host(move |tx| Ok(spill.commit(tx)))
            .await
            .map_err(McpError::from)?
            .map_err(|rej| McpError::from_issue(rej.issue())),
    }
}
