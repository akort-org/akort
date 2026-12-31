//! Honest stub permission broker for B0; lane L8 replaces the methods with live policy and owner cards.

use std::sync::Arc;

use akort_providers::permission::{
    AskKey, OutstandingAsk, PermissionAsk, PermissionBroker, Recorded, Verdict,
};

use crate::Io;
use crate::daemon::AkortDaemon;
use crate::error::Rejection;
use crate::pool::TurnAttempt;
use crate::storage::Tx;

const UNSUPPORTED_REASON: &str = "permission requests are not supported yet";

/// Stub [`PermissionBroker`] wired in B0 until lane L8 implements policy evaluation and owner cards.
pub struct PermissionHub {
    _daemon: Arc<AkortDaemon>,
}

impl PermissionHub {
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        Self { _daemon: daemon }
    }
}

impl PermissionBroker for PermissionHub {
    fn record<'a>(&'a self, ask: PermissionAsk) -> Io<'a, Recorded> {
        Box::pin(async move {
            tracing::warn!(
                agent_id = %ask.key.agent_id,
                tool = %ask.tool,
                "permission request denied: permission requests are not supported yet"
            );
            Recorded::Decided(Verdict::Deny {
                reason: UNSUPPORTED_REASON.to_owned(),
            })
        })
    }

    fn cancel<'a>(&'a self, key: &'a AskKey) -> Io<'a, ()> {
        Box::pin(async move {
            tracing::warn!(
                agent_id = %key.agent_id,
                session_gen = key.session_gen,
                provider_request_ref = %key.provider_request_ref,
                "permission cancel ignored: stub broker does not record cards yet"
            );
        })
    }

    fn delivered<'a>(&'a self, key: &'a AskKey) -> Io<'a, ()> {
        Box::pin(async move {
            tracing::warn!(
                agent_id = %key.agent_id,
                session_gen = key.session_gen,
                provider_request_ref = %key.provider_request_ref,
                "permission delivered ignored: stub broker does not record cards yet"
            );
        })
    }

    fn outstanding<'a>(
        &'a self,
        agent_id: &'a str,
        session_gen: i64,
    ) -> Io<'a, Vec<OutstandingAsk>> {
        Box::pin(async move {
            tracing::warn!(
                agent_id,
                session_gen,
                "permission outstanding queried on stub broker; returning empty list because no cards are written yet"
            );
            Vec::new()
        })
    }
}

/// Filled in by lane L8; nothing opens permission cards yet.
pub fn close_open_in_tx(
    _tx: &mut Tx,
    _agent: &str,
    _attempt: &TurnAttempt,
) -> Result<(), Rejection> {
    Ok(())
}
