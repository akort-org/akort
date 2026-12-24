use akort_proto::v1;
use prost::Message;
use tonic::Status;

use super::{Actor, AkortDaemon};
use crate::authz::CommandAction;
use crate::mission;
use crate::state::DaemonState;
use crate::storage::{Decision, Tx};

pub struct CommandIdentity {
    pub request_id: String,
    pub target: v1::Target,
    pub device: Option<String>,
}

pub trait Command: Message + Clone + Send + Sync + 'static {
    const METHOD: &'static str;
    fn identity(&self, env: &str) -> Result<CommandIdentity, Status>;
    fn decide(tx: &mut Tx, request: &Self) -> Decision;
    fn auth_action(&self, _identity: &CommandIdentity) -> CommandAction {
        CommandAction::OwnerOrDeviceOnly(Self::METHOD)
    }
    /// Vets a fresh mutation after idempotent replay, so pre-upgrade retries still return their receipt; refusals are not recorded.
    fn validate(&self) -> Result<(), Status> {
        Ok(())
    }
    /// Bytes the idempotency digest covers; must stay stable across releases so old receipts replay.
    fn idempotency_bytes(&self) -> Vec<u8> {
        self.encode_to_vec()
    }
    /// Bytes stored in `receipts.request`; never feeds the digest.
    fn ledger_bytes(&self) -> Option<Vec<u8>> {
        None
    }
    /// Slow read-only IO a command needs before the writer lock; only [`AkortDaemon::admit_authorized`] runs it.
    fn admit<'a>(&'a self, _daemon: &'a AkortDaemon, _actor: &'a Actor) -> Option<AdmitFuture<'a>> {
        None
    }
    fn decide_admitted(tx: &mut Tx, request: &Self, _admission: Option<Admission>) -> Decision {
        Self::decide(tx, request)
    }
    /// A non-blocking hook the writer runs with the committed receipt, even when the submitting future is dropped.
    /// `actor` is the one the receipt is stored under.
    fn settled_hook(&self, _daemon: &AkortDaemon, _actor: &Actor) -> Option<SettledHook> {
        None
    }
}

/// Runs on the writer thread right after a command commits; it must never block.
pub type SettledHook = Box<dyn FnOnce(&v1::Receipt) + Send + 'static>;

/// Wakes the activation dispatcher once an `ApplyUpdate(Daemon)` intent commits.
pub(super) fn apply_update_settled(
    request: &v1::ApplyUpdateRequest,
    daemon: &AkortDaemon,
    _actor: &Actor,
) -> Option<SettledHook> {
    if request.apply_target != Some(v1::UpdateApplyTarget::Daemon as i32) {
        return None;
    }
    let notify = daemon.activation_notify();
    Some(Box::new(move |receipt| {
        if receipt_accepted(receipt) {
            notify.notify_one();
        }
    }))
}

pub(super) fn schedule_command_settled<T>(
    _request: &T,
    daemon: &AkortDaemon,
    _actor: &Actor,
) -> Option<SettledHook> {
    let notify = daemon.schedule_notify();
    Some(Box::new(move |receipt| {
        if receipt_accepted(receipt) {
            notify.notify_one();
        }
    }))
}

pub(super) fn send_auto_title_hook(
    _request: &v1::SendRequest,
    daemon: &AkortDaemon,
    _actor: &Actor,
) -> Option<SettledHook> {
    mission::title::send_auto_title_settled(daemon)
}

pub(super) fn send_with_attachments_auto_title_hook(
    _request: &v1::SendWithAttachmentsRequest,
    daemon: &AkortDaemon,
    _actor: &Actor,
) -> Option<SettledHook> {
    mission::title::send_auto_title_settled(daemon)
}

pub(super) fn receipt_accepted(receipt: &v1::Receipt) -> bool {
    matches!(
        receipt.phase.map(v1::ReceiptPhase::try_from),
        Some(Ok(v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed))
    )
}

/// A command's admission result, opaque to the writer.
pub type Admission = Box<dyn std::any::Any + Send>;
pub type AdmitFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Admission> + Send + 'a>>;
/// The writer's pre-replay authorization, also run on the reader before any admission IO.
pub(crate) type AuthorizeCheck =
    dyn Fn(&rusqlite::Connection, &DaemonState) -> Result<(), Status> + Send + Sync;

pub(crate) fn meta_identity(
    meta: Option<&v1::CommandMeta>,
    env: &str,
) -> Result<CommandIdentity, Status> {
    let meta = meta.ok_or_else(|| Status::invalid_argument("meta is required"))?;
    akort_proto::parse_request_id("meta.client_request_id", &meta.client_request_id)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    if meta.device_id.is_empty() {
        return Err(Status::invalid_argument("meta.device_id is required"));
    }
    let target = meta
        .target
        .clone()
        .ok_or_else(|| Status::invalid_argument("meta.target is required"))?;
    if target.environment_id != env {
        return Err(Status::not_found(format!(
            "environment {:?} is not served by this host",
            target.environment_id
        )));
    }
    Ok(CommandIdentity {
        request_id: meta.client_request_id.clone(),
        target,
        device: Some(meta.device_id.clone()),
    })
}

/// Retryable refusal for any agent work, built-in or external, while its session is not admitting.
#[doc(hidden)]
pub const AGENT_NOT_ADMITTING: &str = "agent session is not admitting work; retry";
