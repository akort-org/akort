//! Every step of a launch that may start a process runs under a permit of its own, which names its memory group.

use std::sync::Arc;

use akort_daemon_containment::resources::{Launch, Resources};

use super::{AgentSockets, WithAgentSockets, refused};
use crate::Io;
use crate::pool::{PoolError, RuntimeClass, SessionKey};

/// Whether a step that ended like this may have left something running.
pub(super) fn may_run<T>(outcome: &Result<T, PoolError>) -> bool {
    matches!(outcome, Ok(_) | Err(PoolError::MayStillRun(_)))
}

impl AgentSockets {
    #[cfg(any(unix, windows))]
    fn resources(&self) -> Option<&Arc<Resources>> {
        self.gateway.daemon().resources()
    }

    /// No agent launches here.
    #[cfg(not(any(unix, windows)))]
    fn resources(&self) -> Option<&Arc<Resources>> {
        None
    }

    /// A limit that waits for memory or for agents is tried again.
    pub(super) fn something_ended(&self) {
        if let Some(resources) = self.resources() {
            resources.ended();
        }
    }
}

impl WithAgentSockets {
    /// Holds no lock while it waits; the permit goes back before this returns, or when it is cancelled.
    pub(super) async fn permitted<'s, T: Send>(
        &self,
        key: &SessionKey,
        step: impl FnOnce() -> Io<'s, Result<T, PoolError>> + Send,
    ) -> Result<T, PoolError> {
        let Some(resources) = self.sockets.resources() else {
            return step().await;
        };
        let agent_id = key.agent_id.clone();
        let launch = match self.inner.runtime_class() {
            RuntimeClass::InProcess => Launch::InProcess { agent_id },
            RuntimeClass::PerSessionSubprocess | RuntimeClass::Multiplexed => {
                Launch::Session { agent_id }
            }
        };
        let permit = resources.permit(launch).await.map_err(refused)?;
        let outcome = step().await;
        if may_run(&outcome) {
            permit.started();
        }
        outcome
    }
}
