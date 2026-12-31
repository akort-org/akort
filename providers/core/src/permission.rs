//! How an adapter asks the owner to allow a tool call, and learns the answer.

use std::path::PathBuf;

use akort_daemon_kernel::Io;

use crate::pool::TurnAttempt;

/// `Read` and `AkortTool` only when the adapter can prove it; anything unknown is `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolEffect {
    Read,
    Write,
    Execute,
    AkortTool,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AskKey {
    pub agent_id: String,
    pub session_gen: i64,
    pub attempt: TurnAttempt,
    /// The provider's own request id, as JSON text.
    pub provider_request_ref: String,
}

/// No `Debug`: `input_json` may hold secrets.
#[derive(Clone, PartialEq, Eq)]
pub struct PermissionAsk {
    pub key: AskKey,
    /// Position in the provider's output, where it has one.
    pub stream_seq: Option<u64>,
    pub tool: String,
    pub effect: ToolEffect,
    /// Absolute paths the call names, when the provider lists them.
    pub paths: Vec<PathBuf>,
    pub input_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny {
        reason: String,
    },
    /// The ask was cancelled; nothing is sent to the provider.
    Withdrawn,
}

pub enum Recorded {
    Decided(Verdict),
    /// The card is committed; the ticket waits for the owner.
    Waiting(Box<dyn PermissionTicket>),
}

/// A card whose reply is not confirmed delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutstandingAsk {
    pub key: AskKey,
    pub stream_seq: Option<u64>,
    /// `None` while the owner has not answered.
    pub decision: Option<Verdict>,
}

pub trait PermissionTicket: Send {
    fn verdict(self: Box<Self>) -> Io<'static, Verdict>;
}

pub trait PermissionBroker: Send + Sync {
    /// Returns once the ask is decided or its card is committed. Never waits for the owner. Repeating a key returns the same card.
    fn record<'a>(&'a self, ask: PermissionAsk) -> Io<'a, Recorded>;
    fn cancel<'a>(&'a self, key: &'a AskKey) -> Io<'a, ()>;
    /// The provider confirmed that it has the reply.
    fn delivered<'a>(&'a self, key: &'a AskKey) -> Io<'a, ()>;
    /// Cards of this session's current attempt, open or answered, whose reply is not confirmed delivered.
    fn outstanding<'a>(
        &'a self,
        agent_id: &'a str,
        session_gen: i64,
    ) -> Io<'a, Vec<OutstandingAsk>>;
}

/// For test wirings only: keeps no cards and denies every ask, so it can never grant anything.
#[doc(hidden)]
pub struct FakeBroker;

impl PermissionBroker for FakeBroker {
    fn record<'a>(&'a self, _ask: PermissionAsk) -> Io<'a, Recorded> {
        Box::pin(async {
            Recorded::Decided(Verdict::Deny {
                reason: "this test wiring has no permission broker".into(),
            })
        })
    }

    fn cancel<'a>(&'a self, _key: &'a AskKey) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn delivered<'a>(&'a self, _key: &'a AskKey) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn outstanding<'a>(
        &'a self,
        _agent_id: &'a str,
        _session_gen: i64,
    ) -> Io<'a, Vec<OutstandingAsk>> {
        Box::pin(async { Vec::new() })
    }
}
