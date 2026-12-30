use std::sync::Arc;

use akort_daemon_kernel::session::SessionKey;

use crate::harness::session_store::DispatchBlock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchGateDecision {
    Ready,
    Blocked(DispatchBlock),
}

/// A non-blocking gate answer: `Pending` means a resume is in flight and the outbox is notified when it is warm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchPoll {
    Ready,
    Pending,
    Blocked(DispatchBlock),
}

/// The single act a cold session gates: starting a turn in its native process.
pub trait DispatchGate: Send + Sync {
    /// Returns `Ready` only once every session of the agent is warm and its fences still hold.
    fn await_dispatchable<'a>(&'a self, agent_id: &'a str) -> crate::Io<'a, DispatchGateDecision>;

    /// Never awaits a resume: starts or joins one supervised resume per cold session and returns `Pending`.
    fn poll_dispatchable(self: Arc<Self>, agent_id: String) -> crate::Io<'static, DispatchPoll>;

    /// Starts or joins the supervised resume of a `DispatchCheck::Cold` key; never awaits it.
    fn resume_cold(self: Arc<Self>, _key: SessionKey) {}

    /// The parked refusal of `agent_id`'s resume was reported to a Send it failed; the next Send tries again.
    fn refusal_spent(&self, _agent_id: &str) {}

    /// Whether the outbox may claim new work; checked inside the claim transaction, false once shutdown begins.
    fn admission_open(&self) -> bool {
        true
    }
}

/// Always `Ready`: daemons without a `Hibernator`, and tests that do not exercise hibernation.
#[derive(Debug, Default, Clone, Copy)]
pub struct OpenGate;

impl DispatchGate for OpenGate {
    fn await_dispatchable<'a>(&'a self, _agent_id: &'a str) -> crate::Io<'a, DispatchGateDecision> {
        Box::pin(async { DispatchGateDecision::Ready })
    }

    fn poll_dispatchable(self: Arc<Self>, _agent_id: String) -> crate::Io<'static, DispatchPoll> {
        Box::pin(async { DispatchPoll::Ready })
    }
}
