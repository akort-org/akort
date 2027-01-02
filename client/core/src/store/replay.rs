//! Follows a request that may have reached the host: its receipt first, then its recorded command, never a new one.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use prost::Message;
use sha2::{Digest, Sha256};
use tokio::sync::OwnedMutexGuard;

use super::Inner;
use super::sent::owner::Wish;
use crate::ClientError;
use crate::client::{AkortClient, Rpc};
use crate::command::Command;
use crate::v1;

/// How long a host may take to answer a lookup.
const LOOKUP_LIMIT: Duration = Duration::from_secs(10);

/// How long an attempt may wait for its answer; nothing else ends a call while the connection lives.
fn send_limit(command: &Command) -> Duration {
    // The host itself takes up to two minutes for some of them, such as listing the models of a provider.
    let seconds = if command.resend_eligible() { 30 } else { 150 };
    Duration::from_secs(seconds)
}

/// What `call` returns, or a lost reply once `limit` is over.
async fn limited<T>(limit: Duration, call: Rpc<T>) -> Result<T, ClientError> {
    let silent = || ClientError::Transport(format!("no answer within {limit:?}"));
    let answered = tokio::time::timeout(limit, call).await;
    answered.unwrap_or_else(|_| Err(silent()))
}

/// Keeps two calls with the same id from uploading the same text twice, before there is an intent to own.
#[derive(Default)]
pub(super) struct RequestTurns(Mutex<BTreeMap<String, Weak<tokio::sync::Mutex<()>>>>);

impl RequestTurns {
    pub(super) async fn take(&self, id: &str) -> OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.0.lock();
            turns.retain(|_, turn| turn.strong_count() > 0);
            let known = turns.get(id).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                let turn = Arc::new(tokio::sync::Mutex::new(()));
                turns.insert(id.to_owned(), Arc::downgrade(&turn));
                turn
            })
        };
        turn.lock_owned().await
    }
}

/// What a caller asked for with its own request id: target, fences, delivery mode and body.
pub(super) fn message_identity(request: &v1::SendRequest, thread_id: &str, body: &str) -> String {
    let meta = request.meta.as_ref();
    let target = meta.and_then(|meta| meta.target.as_ref());
    // The mission and agent in the target are looked up in the snapshot, so they may differ between two equal calls.
    let asked = v1::SendRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                environment_id: target.map_or_else(String::new, |t| t.environment_id.clone()),
                thread_id: Some(thread_id.to_owned()),
                owner_epoch: target.map_or(0, |t| t.owner_epoch),
                ..Default::default()
            }),
            expected_revision: meta.map_or(0, |meta| meta.expected_revision),
            ..Default::default()
        }),
        delivery_mode: request.delivery_mode,
        ..Default::default()
    };
    let mut hasher = Sha256::new();
    hasher.update(asked.encode_length_delimited_to_vec());
    hasher.update(body);
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The answer the host gives when an id returns with another request; nothing is sent for it.
pub(super) fn idempotency_conflict(id: &str, target: Option<v1::Target>) -> v1::Receipt {
    v1::Receipt {
        client_request_id: id.to_owned(),
        target,
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        issue: Some(v1::Issue {
            code: Some(v1::IssueCode::IdempotencyConflict as i32),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub(super) fn held(id: &str) -> ClientError {
    unknown(id, "held for validation")
}

/// The error of a command that may have happened; `why` says why nobody knows, and it is no refusal.
pub(super) fn unknown(id: &str, why: impl std::fmt::Display) -> ClientError {
    ClientError::Transport(format!("outcome of {id} unknown: {why}"))
}

/// What a receipt says became of its request; without a known phase the outcome is unknown.
pub(super) fn receipt_phase(receipt: &v1::Receipt) -> Result<v1::ReceiptPhase, ClientError> {
    akort_proto::require_enum("phase", receipt.phase)
        .map_err(|error| malformed(&receipt.client_request_id, &error.to_string()))
}

/// Admits only a receipt that answers request `id` with a known phase.
fn check_receipt(id: &str, receipt: v1::Receipt) -> Result<v1::Receipt, ClientError> {
    if receipt.client_request_id != id {
        let other = format!("it names request `{}`", receipt.client_request_id);
        return Err(malformed(id, &other));
    }
    receipt_phase(&receipt)?;
    Ok(receipt)
}

fn malformed(id: &str, reason: &str) -> ClientError {
    tracing::warn!(client_request_id = %id, reason, "a malformed receipt is refused");
    ClientError::Transport(format!("malformed receipt of {id}: {reason}"))
}

impl Inner {
    /// Starts a call under the lock that `close` takes, so that none starts after the close.
    fn start_call<T>(
        &self,
        call: impl FnOnce(&dyn AkortClient) -> Rpc<T>,
    ) -> Result<Rpc<T>, ClientError> {
        let link = self.uplink.lock();
        let is_open = !link.closed;
        is_open
            .then(|| call(&*self.client))
            .ok_or(ClientError::Closed)
    }

    /// The host's receipt of this request; `None` only when the host says that it has none.
    pub(super) async fn find_receipt(&self, id: &str) -> Result<Option<v1::Receipt>, ClientError> {
        let query = v1::ReceiptQuery {
            environment_id: self.scope.environment_id.clone(),
            device_id: self.scope.device_id.clone(),
            client_request_id: id.to_owned(),
        };
        let call = self.start_call(|host| host.get_receipt(query))?;
        let found = limited(LOOKUP_LIMIT, call).await?;
        match found.lookup {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => {
                check_receipt(id, receipt).map(Some)
            }
            // Only an absence of this very request permits sending it again.
            Some(v1::receipt_lookup::Lookup::Absent(absent)) if absent.client_request_id == id => {
                Ok(None)
            }
            Some(v1::receipt_lookup::Lookup::Absent(absent)) => {
                let other = format!("absence names request `{}`", absent.client_request_id);
                Err(malformed(id, &other))
            }
            None => Err(ClientError::IncompatibleProtocol(
                "empty receipt lookup".into(),
            )),
        }
    }

    /// Sends `command`; a reply that is no receipt of it leaves the outcome unknown, like a lost one.
    pub(super) async fn dispatch_command(
        &self,
        id: &str,
        command: Command,
    ) -> Result<v1::Receipt, ClientError> {
        let limit = send_limit(&command);
        let call = self.start_call(|host| command.dispatch(host))?;
        let receipt = limited(limit, call).await?;
        check_receipt(id, receipt)
    }

    /// Whether the device holds an intent of this id; one from before a restart gets its owner here.
    pub(super) async fn is_held(self: &Arc<Self>, id: &str) -> Result<bool, ClientError> {
        if self.state.lock().intents.contains_key(id) {
            return Ok(true);
        }
        let mut local = self.storage.load(self.scope.clone()).await?;
        let Some(intent) = local.intents.get(id) else {
            return Ok(false);
        };
        let Some(command) = Command::decode(&intent.method, &intent.payload) else {
            return Err(ClientError::DeviceStorage(format!(
                "the stored {} command {id} cannot be read; it is kept and not sent",
                intent.method
            )));
        };
        let message = local.handed_over.remove(id).map(Arc::new);
        let mut state = self.state.lock();
        self.adopt(&mut state, id, command, message);
        self.publish(&mut state);
        Ok(true)
    }

    /// Refuses an id that was first used for another request; an id whose first use is unknown is refused too.
    pub(super) async fn check_identity(
        &self,
        id: &str,
        identity: &str,
        target: Option<v1::Target>,
    ) -> Result<Option<v1::Receipt>, ClientError> {
        let local = self.storage.load(self.scope.clone()).await?;
        let first = local.identities.get(id);
        if first.is_some_and(|first| first == identity) {
            return Ok(None);
        }
        tracing::warn!(
            client_request_id = %id,
            is_first_use_known = first.is_some(),
            "a request id returned with another message; it is refused"
        );
        Ok(Some(idempotency_conflict(id, target)))
    }

    /// Has the owner of `id` find out what became of it. An id that the device does not hold is only looked up.
    pub(super) async fn follow_up(
        self: &Arc<Self>,
        id: &str,
        wish: Wish,
    ) -> Result<v1::Receipt, ClientError> {
        self.is_held(id).await?;
        if let Some(answer) = self.ask(id, wish) {
            return answer.receipt().await;
        }
        let receipt = self.find_receipt(id).await?.ok_or_else(|| held(id))?;
        self.settle_unheld(receipt).receipt().await
    }
}
