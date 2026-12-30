//! Follows a request that may have reached the host: its receipt first, then its recorded command, never a new one.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use parking_lot::Mutex;
use prost::Message;
use sha2::{Digest, Sha256};
use tokio::sync::OwnedMutexGuard;

use super::Inner;
use crate::ClientError;
use crate::client::Rpc;
use crate::command::Command;
use crate::v1;

/// Lets one attempt of a request finish before the next one of the same id starts.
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
fn idempotency_conflict(id: &str, target: Option<v1::Target>) -> v1::Receipt {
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

fn held(id: &str) -> ClientError {
    ClientError::Transport(format!("outcome of {id} unknown; held for validation"))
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
    /// The host's receipt of this request; `None` only when the host says that it has none.
    pub(super) async fn find_receipt(&self, id: &str) -> Result<Option<v1::Receipt>, ClientError> {
        let query = v1::ReceiptQuery {
            environment_id: self.scope.environment_id.clone(),
            device_id: self.scope.device_id.clone(),
            client_request_id: id.to_owned(),
        };
        match self.client.get_receipt(query).await?.lookup {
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
        let receipt = command.dispatch(self.client.as_ref()).await?;
        check_receipt(id, receipt)
    }

    /// The command an earlier attempt recorded under this id, in this process or before a restart.
    pub(super) async fn recorded(&self, id: &str) -> Result<Option<Command>, ClientError> {
        let known = self.state.lock().commands.get(id).cloned();
        if known.is_some() {
            return Ok(known);
        }
        let local = self.storage.load(self.scope.clone()).await?;
        let Some(intent) = local.intents.get(id) else {
            return Ok(None);
        };
        let command = Command::decode(&intent.method, &intent.payload);
        command.map(Some).ok_or_else(|| {
            ClientError::DeviceStorage(format!(
                "the stored {} command {id} cannot be read; it is kept and not sent",
                intent.method
            ))
        })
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

    /// Follows a committed outcome; only explicit absence permits resending an eligible identical intent.
    pub(super) fn reconcile(inner: Arc<Self>, id: String) -> Rpc<v1::Receipt> {
        Box::pin(async move {
            let receipt = match inner.find_receipt(&id).await? {
                Some(receipt) => receipt,
                None => {
                    let command = inner.recorded(&id).await?;
                    let command = command.filter(Command::resend_eligible);
                    let command = command.ok_or_else(|| held(&id))?;
                    inner.dispatch_command(&id, command).await?
                }
            };
            inner.settle(receipt.clone()).await?;
            Ok(receipt)
        })
    }

    /// Repeats a recorded command for a caller that keeps its content: a definite refusal forgets the record, so that the caller may start over.
    pub(super) async fn repeat(
        &self,
        id: &str,
        command: Command,
    ) -> Result<v1::Receipt, ClientError> {
        let sent = match self.find_receipt(id).await {
            Ok(Some(receipt)) => Ok(receipt),
            Ok(None) if command.resend_eligible() => {
                match self.dispatch_command(id, command).await {
                    Err(error) if !error.is_transport() => {
                        self.forget(id).await?;
                        return Err(error);
                    }
                    sent => sent,
                }
            }
            Ok(None) => Err(held(id)),
            Err(error) => Err(error),
        };
        match sent {
            Ok(receipt) => {
                self.settle(receipt.clone()).await?;
                Ok(receipt)
            }
            Err(error) => {
                self.mark_unknown(id);
                Err(error)
            }
        }
    }
}
